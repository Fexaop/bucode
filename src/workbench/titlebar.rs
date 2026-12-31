//! Title bar: app icon, menu bar, command-centre title and window controls
//! (client-side decorations: the parts marked with `window_control_area` are
//! handled by the window manager), plus the dropdown menus.

use std::sync::{Arc, LazyLock};

use blenderui::prelude::*;

use crate::model::commands::{COMMANDS, CommandGroup};

use super::icons;
use super::{PaletteMode, Workbench};

const TITLEBAR_LOGO_SRC: &str = "assets/icons/bucode-logo.svg";
/// The logo is drawn at 19 CSS px tall; decode once at 4x for HiDPI scales.
const TITLEBAR_LOGO_MAX_PX: u32 = 80;

/// `bucode-logo.svg` declares a 738x863 intrinsic size, so it can be rasterised
/// once without losing detail at common display scales. Icons without intrinsic
/// dimensions decode at their tiny SVG viewBox instead, so those stay on
/// `<img src>` where the kit draws them at the physical size.
static TITLEBAR_LOGO: LazyLock<Option<Arc<Image>>> = LazyLock::new(|| {
    let bytes = std::fs::read(TITLEBAR_LOGO_SRC).ok()?;
    Image::decode(&bytes, TITLEBAR_LOGO_MAX_PX, TITLEBAR_LOGO_MAX_PX).map(Arc::new)
});

const MENUS: &[(CommandGroup, &str, &str, f32)] = &[
    (CommandGroup::File, "File", "menu-File", 38.0),
    (CommandGroup::Edit, "Edit", "menu-Edit", 78.0),
    (CommandGroup::Selection, "Selection", "menu-Selection", 116.0),
    (CommandGroup::View, "View", "menu-View", 188.0),
    (CommandGroup::Go, "Go", "menu-Go", 229.0),
    (CommandGroup::Run, "Run", "menu-Run", 263.0),
    (CommandGroup::Terminal, "Terminal", "menu-Terminal", 302.0),
    (CommandGroup::Help, "Help", "menu-Help", 368.0),
];

impl Workbench {
    pub(crate) fn render_titlebar(&mut self, cx: &mut Context<Self>) -> Div {
        let menu_bar_visible = self.settings.menu_bar_visible();
        let mut menubar = div().class("menubar");
        for (group, label, id, _) in MENUS.iter().filter(|_| menu_bar_visible) {
            let group = *group;
            let open = self.menu == Some(group);
            let classes = if open {
                "menu-title open"
            } else {
                "menu-title"
            };
            menubar = menubar.child(
                div()
                    .id(*id)
                    .class(classes)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.menu = if this.menu == Some(group) {
                                None
                            } else {
                                Some(group)
                            };
                            cx.notify();
                        }),
                    )
                    .child(*label),
            );
        }

        let center_text = if !self.workspace.root_name.is_empty() {
            self.workspace.root_name.clone()
        } else if let Some(idx) = self.active {
            self.doc_display_name(idx)
        } else {
            "bucode".to_string()
        };
        let can_go_back = self.navigation.can_go_back();
        let can_go_forward = self.navigation.can_go_forward();
        let center = div()
            .id("title-center")
            .class("title-center")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.open_palette(PaletteMode::QuickOpen);
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("title-back")
                    .class(if can_go_back {
                        "title-nav-btn"
                    } else {
                        "title-nav-btn disabled"
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.go_back();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::ARROW_LEFT)),
            )
            .child(
                div()
                    .id("title-forward")
                    .class(if can_go_forward {
                        "title-nav-btn"
                    } else {
                        "title-nav-btn disabled"
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.go_forward();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::ARROW_RIGHT)),
            )
            .child(div().class("title-search").child(icons::icon(icons::SEARCH)))
            .child(span().class("title-center-text").child(center_text));

        let show_notification_bell = self.settings.notifications_position
            == crate::model::settings::NotificationsPosition::TopRight
            && self.settings.notifications_show_in_titlebar;
        let mut title_notifications = None;
        if show_notification_bell {
            let unread = self.notification_center.unread;
            let mut bell = div()
                .id("title-notifications")
                .class("title-layout-btn title-notifications")
                .title("Notifications")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_notification_center();
                        cx.notify();
                    }),
                )
                .child(icons::icon(if unread > 0 {
                    icons::BELL_DOT
                } else {
                    icons::BELL
                }));
            if unread > 0 {
                bell = bell.child(
                    span()
                        .class("title-notification-badge")
                        .child(unread.to_string()),
                );
            }
            title_notifications = Some(bell);
        }
        let layout_actions = div()
            .class("title-layout-actions")
            .child(
                div()
                    .id("title-toggle-sidebar")
                    .class("title-layout-btn")
                    .title("Toggle Primary Side Bar")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.sidebar_visible = !this.sidebar_visible;
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::LAYOUT_SIDEBAR_LEFT)),
            )
            .child(
                div()
                    .id("title-toggle-panel")
                    .class("title-layout-btn")
                    .title("Toggle Panel")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            if this.panel_visible {
                                this.hide_panel();
                                if matches!(
                                    this.focus,
                                    super::FocusArea::Terminal
                                        | super::FocusArea::DebugConsole
                                        | super::FocusArea::Chat
                                ) {
                                    this.focus = super::FocusArea::Editor;
                                }
                            } else {
                                this.panel_visible = true;
                            }
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::LAYOUT_PANEL)),
            )
            .child(
                div()
                    .id("title-toggle-chat")
                    .class(if self.chat_sidebar_shown() {
                        "title-layout-btn active"
                    } else {
                        "title-layout-btn"
                    })
                    .title("Toggle Chat")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.chat_toggle_sidebar(cx);
                        }),
                    )
                    .child(icons::icon(icons::CHAT_SPARKLE)),
            );
        let layout_actions = match title_notifications {
            Some(bell) => layout_actions.child(bell),
            None => layout_actions,
        };
        let controls = div()
            .class("window-controls")
            .child(layout_actions)
            .child(
                div()
                    .id("win-min")
                    .class("win-btn")
                    .window_control_area(WindowControlArea::Min)
                    .child(icons::icon(icons::CHROME_MINIMIZE)),
            )
            .child(
                div()
                    .id("win-max")
                    .class("win-btn")
                    .window_control_area(WindowControlArea::Max)
                    .child(icons::icon(icons::CHROME_MAXIMIZE)),
            )
            .child(
                div()
                    .id("win-close")
                    .class("win-btn close")
                    .window_control_area(WindowControlArea::Close)
                    .child(icons::icon(icons::CHROME_CLOSE)),
            );

        let logo = match &*TITLEBAR_LOGO {
            Some(logo) => img().image(Arc::clone(logo)),
            None => img().src(TITLEBAR_LOGO_SRC),
        };

        let mut titlebar = div()
            .class("titlebar")
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .class("app-icon")
                    .child(logo.w(px(16.0)).h(px(19.0))),
            );
        if menu_bar_visible {
            titlebar = titlebar.child(menubar);
        }
        titlebar.child(center).child(controls)
    }

    /// The dropdown for the open menu, with a click-catching scrim beneath it.
    pub(crate) fn render_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.settings.menu_bar_visible() {
            self.menu = None;
            return None;
        }
        let group = self.menu?;
        let x = MENUS
            .iter()
            .find(|(g, _, _, _)| *g == group)
            .map(|(_, _, _, x)| *x)
            .unwrap_or(38.0);
        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.menu = None;
                cx.notify();
            }),
        );
        let mut dropdown = div().class("menu-dropdown").left(px(x));
        for cmd in COMMANDS
            .iter()
            .filter(|c| c.menu_group() == group && c.in_menu_bar())
        {
            if cmd.id == "workbench.action.closeFolder" && self.workspace.root.is_none() {
                continue;
            }
            let id = cmd.id;
            let mut row = div()
                .id(format!("menu-item-{}", cmd.id))
                .class("menu-row")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.execute_command(id, window, cx);
                }))
                .child(span().child(cmd.menu_title()));
            if let Some(k) = cmd.keybinding {
                row = row.child(span().class("mkey").child(k));
            }
            dropdown = dropdown.child(row);
        }
        Some(div().child(scrim).child(dropdown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_titlebar_logo_decodes_within_hidpi_budget() {
        let logo = TITLEBAR_LOGO
            .as_ref()
            .expect("assets/icons/bucode-logo.svg should decode");
        assert!(logo.width > 0 && logo.height > 0);
        assert!(logo.width < logo.height);
        assert!(logo.width <= TITLEBAR_LOGO_MAX_PX);
        assert!(logo.height <= TITLEBAR_LOGO_MAX_PX);
    }

    #[test]
    fn menu_ids_are_static_and_unique() {
        let mut ids: Vec<&str> = MENUS.iter().map(|(_, _, id, _)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MENUS.len());
        // Element IDs must keep the historical `menu-{label}` shape.
        for (_, label, id, _) in MENUS {
            assert_eq!(*id, format!("menu-{label}"));
        }
    }
}
