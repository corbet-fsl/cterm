//! Application setup and management

use gtk4::prelude::GtkWindowExt;
use gtk4::{gdk, Application, CssProvider};

use std::path::{Path, PathBuf};

use cterm_app::config::{
    config_path, load_config_from_path, resolve_theme_in_dir, themes_dir, Config,
};
use cterm_ui::theme::Theme;

use crate::notification_bar::ConfigNotice;
use crate::window::CtermWindow;

/// Load configuration and resolve the active theme, collecting any parse or I/O
/// errors for display in the window.
pub(crate) fn load_config_and_theme_with_notices() -> (Config, Theme, Vec<ConfigNotice>) {
    load_config_and_theme_with_notices_in(config_path().as_deref(), themes_dir().as_deref())
}

fn load_config_and_theme_with_notices_in(
    cfg_path: Option<&Path>,
    theme_dir: Option<&Path>,
) -> (Config, Theme, Vec<ConfigNotice>) {
    let mut notices = Vec::new();
    let config = match cfg_path {
        Some(path) => match load_config_from_path(path) {
            Ok(config) => config,
            Err(e) => {
                log::warn!(
                    "Failed to load config {}, using defaults: {}",
                    path.display(),
                    e
                );
                notices.push(ConfigNotice {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                });
                Config::default()
            }
        },
        None => {
            let msg = "Config directory not found".to_string();
            log::warn!("Failed to load config, using defaults: {}", msg);
            notices.push(ConfigNotice {
                path: PathBuf::from("config.toml"),
                message: msg,
            });
            Config::default()
        }
    };

    let (theme, theme_errors) = resolve_theme_in_dir(&config, theme_dir);
    for err in theme_errors {
        log::warn!("Failed to load custom theme: {}", err);
        notices.push(ConfigNotice {
            path: err.path,
            message: err.message,
        });
    }

    (config, theme, notices)
}

/// Build the main UI
pub fn build_ui(app: &Application) {
    let args = crate::get_args();

    // Perform background git sync before loading config
    if !args.managed && cterm_app::background_sync() {
        log::info!("Configuration was updated from git remote");
    }

    // Load configuration and theme, collecting any parse errors for the notice bar
    let (config, theme, notices) = load_config_and_theme_with_notices();

    // Apply CSS styling
    apply_css(&theme);

    // An explicit launch always creates the requested child. Reconnecting here
    // would silently ignore --execute, --directory, and --env.
    if !args.requests_fresh_session() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();

        if let Ok(rt) = rt {
            if let Some(mut restore) = rt.block_on(cterm_app::session_layout::begin_local_restore())
            {
                let mut restored_any = false;
                let mut stream_readies = Vec::new();
                for (window_idx, window_state) in std::mem::take(&mut restore.plan.windows)
                    .into_iter()
                    .enumerate()
                {
                    if let Some(window) = crate::upgrade_receiver::restore_window_from_state(
                        app,
                        &rt,
                        &config,
                        &theme,
                        &notices,
                        window_state,
                        window_idx,
                    ) {
                        stream_readies.extend(window.take_pane_stream_readies());
                        if !restored_any {
                            if args.maximized {
                                window.window.maximize();
                            }
                            if args.fullscreen {
                                window.window.fullscreen();
                            }
                        }
                        window.present();
                        if !restored_any {
                            window.start_wayland_pane_ci_driver();
                        }
                        restored_any = true;
                    }
                }
                cterm_app::session_layout::wait_for_stream_ready(
                    stream_readies,
                    std::time::Duration::from_secs(2),
                );
                drop(restore);
                if restored_any {
                    log::info!("Reconnected to detached daemon sessions, skipping normal startup");
                    return;
                }
            }
        }
    }

    // Normal startup - create the main window with a fresh session
    let opts = args.initial_session_options(&config, 80, 24);
    let window = CtermWindow::new_with_initial_session(
        app,
        &config,
        &theme,
        opts,
        args.initial_title(&config),
        args.title.is_some(),
    );
    window.show_config_notices(&notices);
    if args.maximized {
        window.window.maximize();
    }
    if args.fullscreen {
        window.window.fullscreen();
    }
    window.present();
    window.start_wayland_pane_ci_driver();
}

/// Format an Rgb color as a CSS rgb() value
fn rgb_css(c: &cterm_core::color::Rgb) -> String {
    format!("rgb({},{},{})", c.r, c.g, c.b)
}

/// Build application CSS string for the active theme.
fn build_css(theme: &Theme) -> String {
    let ui = &theme.ui;

    let tab_bar_bg = rgb_css(&ui.tab_bar_background);
    let tab_active_bg = rgb_css(&ui.tab_active_background);
    let tab_active_text = rgb_css(&ui.tab_active_text);
    let tab_inactive_text = rgb_css(&ui.tab_inactive_text);
    let border = rgb_css(&ui.border);
    let (notice_bg, notice_fg, notice_border) = match theme.appearance() {
        cterm_core::ThemeAppearance::Dark => ("#5c3a00", "#fff3cd", "#d97706"),
        cterm_core::ThemeAppearance::Light => ("#fff3cd", "#664d03", "#d97706"),
    };

    format!(
        r#"
        /* Menu bar and split pane chrome */
        menubar {{
            background-color: {tab_bar_bg};
            color: {tab_active_text};
            border-bottom: 1px solid {border};
        }}

        menubar > item {{
            color: {tab_active_text};
            background-color: transparent;
        }}

        menubar > item:hover,
        menubar > item:selected {{
            background-color: alpha({tab_active_bg}, 0.7);
            color: {tab_active_text};
        }}

        paned > separator {{
            background-color: {border};
            min-width: 2px;
            min-height: 2px;
        }}

        /* Terminal drawing area - background handled by Cairo drawing */
        .terminal {{
            padding: 0;
        }}

        .pane-active > .terminal {{
            outline: 1px solid {border};
            outline-offset: -1px;
        }}

        /* Tab bar styling */
        .tab-bar {{
            background-color: {tab_bar_bg};
            padding: 4px 4px 0 4px;
            border-bottom: 1px solid {border};
        }}

        .tab-bar.tab-bar-bottom {{
            padding: 0 4px 4px 4px;
            border-bottom: none;
            border-top: 1px solid {border};
        }}

        .tab-item {{
            border: none;
            border-radius: 6px 6px 2px 2px;
            padding: 4px 12px;
            margin: 0 1px;
            min-height: 0;
            background-color: transparent;
            color: {tab_inactive_text};
            transition: background-color 150ms ease-in-out,
                        color 150ms ease-in-out;
        }}

        .tab-bar.tab-bar-bottom .tab-item {{
            border-radius: 2px 2px 6px 6px;
        }}

        .tab-item:hover {{
            background-color: alpha({tab_active_bg}, 0.5);
            color: {tab_active_text};
        }}

        .tab-item.active {{
            background-color: {tab_active_bg};
            color: {tab_active_text};
        }}

        .tab-item.active:hover {{
            background-color: {tab_active_bg};
        }}

        .tab-item.has-unread {{
            font-weight: bold;
            color: {tab_active_text};
        }}

        .tab-item.has-bell {{
            color: #e8a735;
            font-weight: bold;
        }}

        .tab-item.has-bell .tab-bell-icon {{
            font-size: 10px;
        }}

        .tab-close-button {{
            padding: 0 2px;
            min-width: 16px;
            min-height: 16px;
            border-radius: 4px;
            opacity: 0;
            transition: opacity 150ms ease-in-out,
                        background-color 150ms ease-in-out;
        }}

        .tab-item:hover .tab-close-button {{
            opacity: 0.7;
        }}

        .tab-item.active .tab-close-button {{
            opacity: 0.7;
        }}

        .tab-close-button:hover {{
            background-color: alpha(rgb(255,80,80), 0.3);
            opacity: 1.0;
        }}

        /* New tab button */
        .new-tab-button {{
            padding: 4px 8px;
            border-radius: 4px;
            min-height: 0;
            margin: 0 2px 4px 2px;
            color: {tab_inactive_text};
            background-color: transparent;
            transition: background-color 150ms ease-in-out,
                        color 150ms ease-in-out;
        }}

        .new-tab-button:hover {{
            color: {tab_active_text};
            background-color: alpha({tab_active_bg}, 0.5);
        }}

        /* Notification bar */
        .notification-bar {{
            background-color: {tab_bar_bg};
            border-bottom: 1px solid {border};
            padding: 4px 8px;
        }}

        .notification-bar label {{
            color: {tab_active_text};
        }}

        .notification-bar button {{
            min-height: 0;
            padding: 2px 12px;
            border-radius: 4px;
        }}

        /* Config / theme error notice bar */
        .config-notice-bar {{
            background-color: {notice_bg};
            border-bottom: 1px solid {notice_border};
            padding: 6px 8px;
        }}

        .config-notice-bar label {{
            color: {notice_fg};
        }}

        .config-notice-bar button {{
            min-height: 0;
            padding: 2px 12px;
            border-radius: 4px;
        }}

        /* Search bar floating over a terminal pane */
        .search-bar {{
            background-color: {tab_bar_bg};
            border: 1px solid {border};
            border-radius: 6px;
            padding: 4px;
        }}

        .search-bar label {{
            color: {tab_active_text};
        }}

        .search-bar button {{
            min-height: 0;
            min-width: 0;
            padding: 2px 6px;
        }}

        /* Remove popover shadow - alpha compositing is unreliable on X11 */
        popover {{
            margin: 0;
        }}
        popover > contents {{
            box-shadow: none;
        }}
        "#
    )
}

/// Apply CSS styling and Adwaita color scheme matching the active theme.
pub(crate) fn apply_css(theme: &Theme) {
    #[cfg(feature = "adwaita")]
    {
        let scheme = match theme.appearance() {
            cterm_core::ThemeAppearance::Dark => libadwaita::ColorScheme::ForceDark,
            cterm_core::ThemeAppearance::Light => libadwaita::ColorScheme::ForceLight,
        };
        libadwaita::StyleManager::default().set_color_scheme(scheme);
    }

    let provider = CssProvider::new();
    let css = build_css(theme);
    provider.load_from_data(&css);

    // Apply to the default display
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_css_styles_menubar_and_paned_separator_with_theme_colors() {
        for theme in [Theme::dark(), Theme::tokyo_night()] {
            let css = build_css(&theme);
            let bg = rgb_css(&theme.ui.tab_bar_background);
            let fg = rgb_css(&theme.ui.tab_active_text);
            let border = rgb_css(&theme.ui.border);

            assert!(css.contains("menubar"));
            assert!(css.contains("paned > separator"));
            assert!(css.contains(".tab-bar.tab-bar-bottom"));
            assert!(css.contains(&format!("background-color: {bg};")));
            assert!(css.contains(&format!("color: {fg};")));
            assert!(css.contains(&format!("background-color: {border};")));
        }
    }

    #[test]
    fn build_css_styles_config_notice_bar_for_dark_and_light_themes() {
        let dark_css = build_css(&Theme::dark());
        assert!(dark_css.contains(".config-notice-bar"));
        assert!(dark_css.contains("background-color: #5c3a00;"));
        assert!(dark_css.contains("color: #fff3cd;"));

        let light_css = build_css(&Theme::light());
        assert!(light_css.contains(".config-notice-bar"));
        assert!(light_css.contains("background-color: #fff3cd;"));
        assert!(light_css.contains("color: #664d03;"));
    }

    #[test]
    fn load_config_and_theme_with_notices_collects_both_errors() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(
            std::env::temp_dir().join(format!("cterm-gtk-notice-test-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&dir.0);
        let cfg_path = dir.0.join("config.toml");
        let themes_dir = dir.0.join("themes");
        std::fs::create_dir_all(&themes_dir).unwrap();
        let bad_theme = themes_dir.join("bad.toml");

        std::fs::write(&cfg_path, "[general\nscrollback_lines = nope").unwrap();
        std::fs::write(&bad_theme, "[colors]\nbackground = \"not-a-color\"\n").unwrap();

        let (config, theme, notices) =
            load_config_and_theme_with_notices_in(Some(&cfg_path), Some(&themes_dir));
        assert_eq!(
            config.general.scrollback_lines,
            Config::default().general.scrollback_lines
        );
        assert_eq!(theme.name, Theme::dark().name);
        assert_eq!(notices.len(), 2, "expected 2 notices, got {notices:?}");
        assert_eq!(notices[0].path, cfg_path);
        assert_eq!(notices[1].path, bad_theme);
        assert!(notices[1].message.contains("invalid hex color"));
    }
}
