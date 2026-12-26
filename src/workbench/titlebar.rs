//! Title bar: app icon, menu bar, command-centre title and window controls
//! (client-side decorations: the parts marked with `window_control_area` are
//! handled by the window manager), plus the dropdown menus.

use blenderui::prelude::*;

use crate::model::commands::{COMMANDS, CommandGroup};

use super::{PaletteMode, Workbench};

const MENUS: &[(CommandGroup, &str, f32)] = &[
    (CommandGroup::File, "File", 35.0),
    (CommandGroup::Edit, "Edit", 74.0),
    (CommandGroup::Selection, "Selection", 110.0),
    (CommandGroup::View, "View", 179.0),
    (CommandGroup::Go, "Go", 219.0),
    (CommandGroup::Run, "Run", 249.0),
    (CommandGroup::Preferences, "Preferences", 284.0),
    (CommandGroup::Terminal, "Terminal", 390.0),
    (CommandGroup::Help, "Help", 455.0),
];

impl Workbench {
    pub(crate) fn render_titlebar(&mut self, cx: &mut Context<Self>) -> Div {
        let mut menubar = div().class("menubar");
        for (group, label, _) in MENUS {
            let group = *group;
            let open = self.menu == Some(group);
            let classes = if open {
                "menu-title open"
            } else {
                "menu-title"
            };
            let id = format!("menu-{label}");
            menubar = menubar.child(
                div()
                    .id(id)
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

        let title = self.title_text();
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
            .child(title);

        let controls = div()
            .class("window-controls")
            .child(
                div()
                    .id("win-min")
                    .class("win-btn")
                    .window_control_area(WindowControlArea::Min)
                    .child(img().src("assets/icons/min.svg")),
            )
            .child(
                div()
                    .id("win-max")
                    .class("win-btn")
                    .window_control_area(WindowControlArea::Max)
                    .child(img().src("assets/icons/max.svg")),
            )
            .child(
                div()
                    .id("win-close")
                    .class("win-btn close")
                    .window_control_area(WindowControlArea::Close)
                    .child(img().src("assets/icons/close.svg")),
            );

        div()
            .class("titlebar")
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .class("app-icon")
                    .child(div().class("logo").child("b")),
            )
            .child(menubar)
            .child(center)
            .child(controls)
    }

    /// The dropdown for the open menu, with a click-catching scrim beneath it.
    pub(crate) fn render_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let group = self.menu?;
        let mut rows: Vec<Div> = Vec::new();
        for cmd in COMMANDS.iter().filter(|c| c.group == group) {
            let id = cmd.id;
            let mut row = div()
                .id(format!("menu-item-{}", cmd.id))
                .class("menu-row")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.execute_command(id, window, cx);
                }))
                .child(span().child(cmd.title.to_string()));
            if let Some(k) = cmd.keybinding {
                row = row.child(span().class("mkey").child(k.to_string()));
            }
            rows.push(row);
        }

        let x = MENUS
            .iter()
            .find(|(g, _, _)| *g == group)
            .map(|(_, _, x)| *x)
            .unwrap_or(35.0);
        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.menu = None;
                cx.notify();
            }),
        );
        let mut dropdown = div().class("menu-dropdown").css("left", format!("{x}px"));
        for row in rows {
            dropdown = dropdown.child(row);
        }
        Some(div().child(scrim).child(dropdown))
    }
}
