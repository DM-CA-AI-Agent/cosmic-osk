// SPDX-License-Identifier: GPL-3.0-only

//! The keyboard on screen, and what drives it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use cosmic_config::CosmicConfigEntry;
use cosmic_gpui::{Activation, CosmicTheme, Mode, rgba};
use cosmic_osk_config::{AppTheme, Config};
use futures::StreamExt;
use futures::channel::mpsc::{self, UnboundedReceiver};
use gilrs::{Button, EventType, GamepadId};
use gpui::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui::prelude::*;
use gpui::{
    AnyElement, AnyWindowHandle, App, AsyncApp, Bounds, Context, Div, FontWeight, MouseButton,
    MouseDownEvent, MouseMoveEvent, Pixels, Point, Rgba, SharedString, Stateful, Task,
    TouchDragEvent, TouchPhase, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds,
    WindowId, WindowKind, WindowOptions, canvas, div, point, px, size, svg,
};
use unicode_width::UnicodeWidthStr;
use xkbcommon::xkb;

use crate::fl;
use crate::gamepad::{Command, Gamepads};
use crate::input::{self, BUTTON_LEFT, BUTTON_RIGHT, Sender, Update};
use crate::keys::{self, Keys, Position, Stroke};
use crate::layout::{Key, KeyCode, KeyIcon, KeyKind, KeyLevel, Layout};

const KEY_SIZE: f32 = 64.0;
const PADDING: f32 = 4.0;
/// How long a text field has to stay focused, or unfocused, before the keyboard
/// follows. Moving between fields reports both in quick succession.
const TEXT_INPUT_SETTLE: Duration = Duration::from_millis(100);
const MOTION_FRAME: Duration = Duration::from_millis(8);
const THEMED_ICONS: &[&str] = &[
    "edit-clear-symbolic",
    "media-playback-pause-symbolic",
    "media-playback-start-symbolic",
    "media-seek-backward-symbolic",
    "media-seek-forward-symbolic",
    "object-select-symbolic",
    "pan-down-symbolic",
    "pan-end-symbolic",
    "pan-start-symbolic",
    "pan-up-symbolic",
    "view-more-symbolic",
    "window-close-symbolic",
];

pub struct Services {
    pub activations: UnboundedReceiver<Activation>,
    pub input: UnboundedReceiver<input::Event>,
    pub pads: UnboundedReceiver<(GamepadId, EventType)>,
    pub session: zbus::Connection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShowReason {
    /// The "always show" setting.
    Always,
    /// Asked for by the gamepad shortcut.
    Manual,
    /// A text field was focused.
    TextInput,
    None,
}

enum Surface {
    Closed,
    /// The number tells a late open apart from the one that is wanted.
    Opening(u64),
    Open(AnyWindowHandle),
}

pub struct Osk {
    config_handler: Option<cosmic_config::Config>,
    config: Config,
    sender: Sender,
    keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
    group: u32,
    layouts: Vec<Layout>,
    keys: Keys,
    /// The key held by the mouse, and the one held by a finger.
    mouse_key: Option<(KeyKind, KeyCode)>,
    touch_key: Option<(KeyKind, KeyCode)>,
    focus: Option<Position>,
    pads: Gamepads,
    gamepad_shown: bool,
    docked: bool,
    layer: Layer,
    surface: Surface,
    openings: u64,
    show_reason: ShowReason,
    menu_open: bool,
    /// Width and height of the keyboard.
    size: (f32, f32),
    /// Where a floating keyboard was dragged to; centred at the bottom if never.
    origin: Option<(f32, f32)>,
    /// From the keyboard's corner to where it was taken hold of.
    drag: Option<(f32, f32)>,
    icons: HashMap<&'static str, PathBuf>,
    text_input_timer: Option<Task<()>>,
    motion: Option<Task<()>>,
    _config_watcher: Option<Box<dyn std::any::Any>>,
    _session: zbus::Connection,
}

impl Osk {
    pub fn new(
        config_handler: Option<cosmic_config::Config>,
        config: Config,
        services: Services,
        cx: &mut Context<Self>,
    ) -> Self {
        let Services {
            mut activations,
            mut input,
            mut pads,
            session,
        } = services;

        cx.spawn(async move |this, cx: &mut AsyncApp| {
            while let Some(activation) = activations.next().await {
                let Activation::Action { action, .. } = activation else {
                    log::warn!("ignoring an activation without an action");
                    continue;
                };
                this.update(cx, |this, cx| this.subcommand(&action, cx))?;
            }
            anyhow::Ok(())
        })
        .detach();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            while let Some(event) = input.next().await {
                this.update(cx, |this, cx| this.input_event(event, cx))?;
            }
            anyhow::Ok(())
        })
        .detach();
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            while let Some((id, event)) = pads.next().await {
                this.update(cx, |this, cx| this.gamepad_event(id, event, cx))?;
            }
            anyhow::Ok(())
        })
        .detach();

        let watcher = config_handler
            .as_ref()
            .and_then(|handler| Self::watch_config(handler, cx));
        let icons = THEMED_ICONS
            .iter()
            .filter_map(|&name| Some((name, cosmic_gpui::lookup_icon(name)?)))
            .collect();

        apply_theme(config.app_theme, cx);
        Self {
            config_handler,
            config,
            sender: Sender::default(),
            keymap: None,
            xkb_state: None,
            group: 0,
            layouts: Vec::new(),
            keys: Keys::default(),
            mouse_key: None,
            touch_key: None,
            focus: None,
            pads: Gamepads::default(),
            gamepad_shown: false,
            docked: true,
            layer: Layer::Top,
            surface: Surface::Closed,
            openings: 0,
            show_reason: ShowReason::None,
            menu_open: false,
            size: (0.0, 0.0),
            origin: None,
            drag: None,
            icons,
            text_input_timer: None,
            motion: None,
            _config_watcher: watcher,
            _session: session,
        }
    }

    fn watch_config(
        handler: &cosmic_config::Config,
        cx: &mut Context<Self>,
    ) -> Option<Box<dyn std::any::Any>> {
        let (sender, mut changes) = mpsc::unbounded();
        let watcher = handler
            .watch(move |handler, _| {
                let config = Config::get_entry(handler).unwrap_or_else(|(errors, config)| {
                    log::warn!("config errors: {errors:?}");
                    config
                });
                sender.unbounded_send(config).ok();
            })
            .map_err(|err| log::warn!("not following setting changes: {err}"))
            .ok()?;
        cx.spawn(async move |this, cx: &mut AsyncApp| {
            while let Some(config) = changes.next().await {
                this.update(cx, |this, cx| {
                    if this.config != config {
                        this.config = config;
                        this.apply_config(cx);
                    }
                })?;
            }
            anyhow::Ok(())
        })
        .detach();
        Some(Box::new(watcher))
    }

    pub fn subcommand(&mut self, subcommand: &str, cx: &mut Context<Self>) {
        match subcommand {
            "show" => {
                self.change_config(cx, |config, handler| config.set_always_shown(handler, true))
            }
            "hide" => self.change_config(cx, |config, handler| {
                config.set_always_shown(handler, false)
            }),
            "overlay" => self.layer = Layer::Overlay,
            _ => log::warn!("unknown subcommand {subcommand:?}"),
        }
    }

    fn change_config(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Config, &cosmic_config::Config) -> Result<bool, cosmic_config::Error>,
    ) {
        let Some(handler) = &self.config_handler else {
            log::warn!("cannot save settings: no config handler");
            return;
        };
        if let Err(err) = change(&mut self.config, handler) {
            log::warn!("failed to save settings: {err}");
        }
        self.apply_config(cx);
    }

    /// Makes the screen match the settings and the keymap.
    fn apply_config(&mut self, cx: &mut Context<Self>) {
        apply_theme(self.config.app_theme, cx);
        self.rebuild_layouts(cx);
        if self.config.always_shown {
            self.show(ShowReason::Always, cx);
        } else if self.show_reason == ShowReason::Always {
            self.hide(false, cx);
        }
        cx.notify();
    }

    fn rebuild_layouts(&mut self, cx: &mut Context<Self>) {
        let Some(keymap) = &self.keymap else {
            return;
        };
        self.layouts = Layout::all(keymap, &self.config).unwrap_or_default();
        let size = keys::surface_size(&self.layouts, KEY_SIZE, PADDING);
        if size != self.size {
            self.size = size;
            if !matches!(self.surface, Surface::Closed) {
                self.reopen(cx);
            }
        }
    }

    fn input_event(&mut self, event: input::Event, cx: &mut Context<Self>) {
        match event {
            input::Event::Connected(connection) => self.sender.connected(connection),
            input::Event::TextInput(active) => self.text_input(active, cx),
            input::Event::Ei(event) => match self.sender.event(event) {
                Some(Update::Keymap(keymap)) => {
                    self.xkb_state = Some(xkb::State::new(&keymap));
                    self.keymap = Some(keymap);
                    self.apply_config(cx);
                }
                Some(Update::Modifiers {
                    depressed,
                    latched,
                    locked,
                    group,
                }) => {
                    self.group = group;
                    if let Some(state) = &mut self.xkb_state {
                        state.update_mask(depressed, latched, locked, group, group, group);
                    }
                    cx.notify();
                }
                None => {}
            },
        }
    }

    fn text_input(&mut self, active: bool, cx: &mut Context<Self>) {
        let visible = !matches!(self.surface, Surface::Closed);
        if !self.config.ime_activation || visible == active {
            self.text_input_timer = None;
            return;
        }
        self.text_input_timer = Some(cx.spawn(async move |this, cx: &mut AsyncApp| {
            cx.background_executor().timer(TEXT_INPUT_SETTLE).await;
            this.update(cx, |this, cx| {
                if active {
                    this.show(ShowReason::TextInput, cx);
                } else if this.show_reason == ShowReason::TextInput && !this.config.always_shown {
                    this.hide(false, cx);
                }
            })
            .ok();
        }));
    }

    fn show(&mut self, reason: ShowReason, cx: &mut Context<Self>) {
        // Without a keymap there are no keys to show; `apply_config` asks again.
        if !matches!(self.surface, Surface::Closed) || self.layouts.is_empty() {
            return;
        }
        self.show_reason = reason;
        self.open(cx);
    }

    /// `by_user` is a press of the close button, which also turns off "always show".
    fn hide(&mut self, by_user: bool, cx: &mut Context<Self>) {
        self.release_all();
        self.menu_open = false;
        self.drag = None;
        self.pads.rest();
        self.close(cx);
        if by_user && self.config.always_shown {
            self.change_config(cx, |config, handler| {
                config.set_always_shown(handler, false)
            });
        }
    }

    fn reopen(&mut self, cx: &mut Context<Self>) {
        self.release_all();
        self.drag = None;
        self.close(cx);
        self.open(cx);
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        self.openings += 1;
        let opening = self.openings;
        self.surface = Surface::Opening(opening);
        let height = self.size.1;
        let (anchor, surface_size, exclusive_zone) = if self.docked {
            (
                Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                size(px(0.), px(height)),
                Some(px(height)),
            )
        } else {
            // Floating: a clear surface over the screen, with the keyboard the
            // only part of it that takes input.
            (
                Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
                size(px(0.), px(0.)),
                None,
            )
        };
        let options = WindowOptions {
            titlebar: None,
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: surface_size,
            })),
            app_id: Some(Config::ID.to_string()),
            window_background: WindowBackgroundAppearance::Transparent,
            kind: WindowKind::LayerShell(LayerShellOptions {
                namespace: "cosmic-osk".to_string(),
                layer: self.layer,
                anchor,
                exclusive_zone,
                // Typing must not move the keyboard focus here.
                keyboard_interactivity: KeyboardInteractivity::None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let root = cx.entity();
        // The window draws this entity, so open it once this update is over.
        cx.defer(move |cx| {
            let view = root.clone();
            let task = cx.open_window(options, move |_, _| view);
            cx.spawn(async move |cx: &mut AsyncApp| {
                let opened = task.await;
                cx.update(|cx| match opened {
                    Ok(handle) => {
                        let wanted = root.update(cx, |this, _| {
                            let wanted =
                                matches!(this.surface, Surface::Opening(n) if n == opening);
                            if wanted {
                                this.surface = Surface::Open(handle.into());
                            }
                            wanted
                        });
                        if !wanted {
                            close_window(handle.into(), cx);
                        }
                    }
                    Err(err) => {
                        log::error!("failed to open the keyboard: {err:#}");
                        root.update(cx, |this, _| this.surface = Surface::Closed);
                    }
                });
            })
            .detach();
        });
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Surface::Open(handle) = std::mem::replace(&mut self.surface, Surface::Closed) {
            cx.defer(move |cx| close_window(handle, cx));
        }
    }

    /// The compositor closed the surface, as when its screen goes away.
    pub fn window_closed(&mut self, id: WindowId, cx: &mut Context<Self>) {
        if matches!(&self.surface, Surface::Open(handle) if handle.window_id() == id) {
            self.surface = Surface::Closed;
            self.release_all();
            self.drag = None;
            cx.notify();
        }
    }

    fn set_docked(&mut self, docked: bool, cx: &mut Context<Self>) {
        if docked != self.docked {
            self.docked = docked;
            self.menu_open = false;
            if !matches!(self.surface, Surface::Closed) {
                self.reopen(cx);
            }
        }
    }

    fn send(&mut self, strokes: Vec<Stroke>) {
        if !strokes.is_empty() {
            self.sender.keys(&strokes);
        }
    }

    fn release_all(&mut self) {
        self.mouse_key = None;
        self.touch_key = None;
        let strokes = self.keys.release_all();
        self.send(strokes);
    }

    fn press(&mut self, kind: KeyKind, keycode: KeyCode, pressed: bool, cx: &mut Context<Self>) {
        let strokes = self.keys.key(kind, keycode, pressed);
        self.send(strokes);
        cx.notify();
    }

    fn release_mouse(&mut self, cx: &mut Context<Self>) {
        self.drag = None;
        if let Some((kind, keycode)) = self.mouse_key.take() {
            self.press(kind, keycode, false, cx);
        }
    }

    fn release_touch(&mut self, cx: &mut Context<Self>) {
        self.drag = None;
        if let Some((kind, keycode)) = self.touch_key.take() {
            self.press(kind, keycode, false, cx);
        }
    }

    fn start_drag(&mut self, at: Point<Pixels>, screen: (f32, f32), cx: &mut Context<Self>) {
        if self.docked || self.drag.is_some() {
            return;
        }
        let origin = self.floating_origin(screen);
        self.drag = Some((f32::from(at.x) - origin.0, f32::from(at.y) - origin.1));
        let strokes = self.keys.release_momentary();
        self.send(strokes);
        cx.notify();
    }

    fn drag_to(&mut self, at: Point<Pixels>, screen: (f32, f32), cx: &mut Context<Self>) {
        let Some(offset) = self.drag else {
            return;
        };
        let origin = (f32::from(at.x) - offset.0, f32::from(at.y) - offset.1);
        self.origin = Some(keys::clamp(origin, self.panel_size(screen), screen));
        cx.notify();
    }

    fn floating_origin(&self, screen: (f32, f32)) -> (f32, f32) {
        let (width, height) = self.panel_size(screen);
        let origin = self
            .origin
            .unwrap_or(((screen.0 - width) / 2.0, screen.1 - height));
        keys::clamp(origin, self.panel_size(screen), screen)
    }

    /// The floating keyboard's size on a screen of `screen`.
    fn panel_size(&self, screen: (f32, f32)) -> (f32, f32) {
        let width = self.size.0 * keys::fit(self.size.0, screen.0) + 16.;
        (width, self.size.1)
    }

    fn layout(&self) -> Option<&Layout> {
        self.layouts.get(self.group as usize)
    }

    fn level<'a>(&self, key: &'a Key) -> &'a KeyLevel {
        let level = match (key.keycode, &self.xkb_state) {
            (Some(keycode), Some(state)) => state.key_get_level(keycode.xkb(), self.group) as usize,
            _ => 0,
        };
        key.levels.get(level).unwrap_or(&key.levels[0])
    }

    fn gamepad_event(&mut self, id: GamepadId, event: EventType, cx: &mut Context<Self>) {
        let visible = !matches!(self.surface, Surface::Closed);
        let command = self
            .pads
            .event(id, event, visible, self.config.gamepad_shortcut);
        if visible && !self.gamepad_shown {
            self.gamepad_shown = true;
            cx.notify();
        }
        if self.pads.is_moving() && self.motion.is_none() {
            self.motion = Some(cx.spawn(async move |this, cx: &mut AsyncApp| {
                loop {
                    cx.background_executor().timer(MOTION_FRAME).await;
                    let Ok(moving) = this.update(cx, |this, _| this.move_pointer()) else {
                        return;
                    };
                    if !moving {
                        break;
                    }
                }
                this.update(cx, |this, _| this.motion = None).ok();
            }));
        }
        let Some(command) = command else {
            return;
        };
        match command {
            Command::Show => self.show(ShowReason::Manual, cx),
            Command::Hide => self.hide(true, cx),
            Command::ToggleDock => self.set_docked(!self.docked, cx),
            Command::Focus(direction) => {
                if let Some(layout) = self.layout() {
                    self.focus = Some(keys::move_focus(layout, self.focus, direction));
                    cx.notify();
                }
            }
            Command::PressFocused(pressed) => {
                let target = self.focus.and_then(|(row, col)| {
                    let key = self.layout()?.rows.get(row)?.get(col)?;
                    Some((self.level(key).kind, key.keycode?))
                });
                if let Some((kind, keycode)) = target {
                    self.press(kind, keycode, pressed, cx);
                }
            }
            Command::Click { right, pressed } => {
                let button = if right { BUTTON_RIGHT } else { BUTTON_LEFT };
                self.sender.button(button, pressed);
            }
            Command::Mapped(button, pressed) => {
                let keycode = self.layout().and_then(|layout| {
                    layout
                        .rows
                        .iter()
                        .flatten()
                        .find(|key| key.gamepad_mapping == Some(button))?
                        .keycode
                });
                if let Some(keycode) = keycode {
                    // An ordinary press even for Shift, so that it does not latch.
                    self.press(KeyKind::Normal, keycode, pressed, cx);
                }
            }
        }
    }

    /// Sends what the sticks have moved since last time. False once they rest.
    fn move_pointer(&mut self) -> bool {
        for movement in self.pads.frame(Instant::now()) {
            if movement.scrolling {
                self.sender.scroll(movement.dx, movement.dy);
            } else {
                self.sender.motion(movement.dx, movement.dy);
            }
        }
        self.pads.is_moving()
    }

    fn themed(&self, name: &str, size: f32, color: Rgba) -> Option<AnyElement> {
        let path = self.icons.get(name)?;
        Some(cosmic_gpui::icon(path.clone(), px(size), color))
    }

    fn key_element(
        &self,
        position: Position,
        key: &Key,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = CosmicTheme::get(cx);
        let level = self.level(key);
        let (held, selected) = match key.keycode {
            Some(keycode) => {
                let selected = match level.kind {
                    KeyKind::Mod { sticky: true, .. } => self.keys.is_latched(keycode),
                    KeyKind::Mod { name, .. } => self.xkb_state.as_ref().is_some_and(|state| {
                        state.mod_name_is_active(name, xkb::STATE_MODS_EFFECTIVE)
                    }),
                    KeyKind::Normal => false,
                };
                (self.keys.is_held(keycode), selected)
            }
            None => (false, false),
        };
        let colors = &theme.text_button;
        let (hover, pressed) = (rgba(colors.hover), rgba(colors.pressed));
        let fill = rgba(colors.selected);
        let text = if selected {
            rgba(theme.accent_text_color())
        } else {
            rgba(theme.background(false).on)
        };
        let ring = if self.gamepad_shown && self.focus == Some(position) {
            rgba(theme.accent_color())
        } else {
            gpui::transparent_black().into()
        };

        let picture = level.icon.and_then(|icon| match icon {
            KeyIcon::Themed(name) => self.themed(name, 20., text),
            KeyIcon::Built(path) => Some(
                svg()
                    .path(path)
                    .size(px(20.))
                    .text_color(text)
                    .into_any_element(),
            ),
        });
        let hint = key
            .gamepad_mapping
            .filter(|_| self.gamepad_shown)
            .and_then(gamepad_picture);

        let target = key.keycode.map(|keycode| (level.kind, keycode));
        let touch = target.filter(|_| !self.menu_open);
        let this = cx.entity().downgrade();
        let label: SharedString = level.name.clone().into();
        let narrow = level.name.width() <= 1;

        div()
            .id(("key", position.0 * 100 + position.1))
            .relative()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .gap_1()
            .rounded(px(theme.radius_s()[0]))
            .border_2()
            .border_color(ring)
            .text_color(text)
            .text_size(px(if narrow { 18. } else { 16. }))
            .when(selected, |d| d.bg(fill).font_weight(FontWeight::SEMIBOLD))
            .hover(move |s| s.bg(hover))
            .when(held, |d| d.bg(pressed))
            .when_some(hint, |d, hint| {
                d.child(svg().path(hint).size(px(24.)).text_color(text))
            })
            .map(|d| match picture {
                Some(picture) => d.child(picture),
                None => d.child(label),
            })
            .when_some(target, |d, (kind, keycode)| {
                d.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.mouse_key = Some((kind, keycode));
                        this.press(kind, keycode, true, cx);
                    }),
                )
            })
            // A finger presses the key as it lands and holds it until it lifts.
            .child(on_touch_start(move |window, cx| {
                let Some((kind, keycode)) = touch else {
                    return false;
                };
                window.prevent_default();
                this.update(cx, |this, cx| {
                    this.touch_key = Some((kind, keycode));
                    this.press(kind, keycode, true, cx);
                })
                .ok();
                true
            }))
    }

    fn grid(&self, scale: f32, cx: &mut Context<Self>) -> AnyElement {
        let Some(layout) = self.layout() else {
            return div().child("missing layout").into_any_element();
        };
        let mut grid = div().flex().flex_col().flex_none();
        for (row_i, keys) in layout.rows.iter().enumerate() {
            let mut row = div().flex().flex_none();
            for (col, key) in keys.iter().enumerate() {
                if key.spacer {
                    row = row.child(div().w(px(2. * PADDING * scale)));
                }
                row = row.child(
                    div()
                        .flex_none()
                        .w(px(KEY_SIZE * key.width * scale))
                        .h(px(KEY_SIZE))
                        .p(px(PADDING * scale))
                        .child(self.key_element((row_i, col), key, cx)),
                );
            }
            grid = grid.child(row);
        }
        grid.into_any_element()
    }

    fn tool_button(
        &self,
        id: &'static str,
        picture: AnyElement,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> Stateful<Div> {
        let theme = CosmicTheme::get(cx);
        let hover = rgba(theme.text_button.hover);
        let pressed = rgba(theme.text_button.pressed);
        div()
            .id(id)
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(32.))
            .rounded(px(theme.radius_s()[0]))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .active(move |s| s.bg(pressed))
            .child(picture)
            // A press here is not the start of a drag.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| on_click(this, cx)))
            .child(on_touch_start(|_, _| true))
    }

    fn top_bar(&self, cx: &mut Context<Self>) -> Div {
        let color = rgba(CosmicTheme::get(cx).background(false).on);
        let fallback = |text: &'static str| div().child(text).into_any_element();
        let more = self
            .themed("view-more-symbolic", 16., color)
            .unwrap_or_else(|| fallback("⋮"));
        let close = self
            .themed("window-close-symbolic", 16., color)
            .unwrap_or_else(|| fallback("×"));
        let (dock_picture, dock) = if self.docked {
            ("keyboard-undock.svg", false)
        } else {
            ("keyboard-dock.svg", true)
        };
        let dock_picture = svg()
            .path(dock_picture)
            .size(px(16.))
            .text_color(color)
            .into_any_element();

        div()
            .flex()
            .flex_none()
            .items_center()
            .child(self.tool_button("menu", more, cx, |this, cx| {
                this.menu_open = !this.menu_open;
                cx.notify();
            }))
            .child(div().flex_1())
            .child(self.tool_button("dock", dock_picture, cx, move |this, cx| {
                this.set_docked(dock, cx)
            }))
            .child(self.tool_button("close", close, cx, |this, cx| this.hide(true, cx)))
    }

    fn menu(&self, cx: &mut Context<Self>) -> Div {
        let theme = CosmicTheme::get(cx);
        let background = theme.primary(false);
        let color = rgba(background.on);
        let hover = rgba(theme.text_button.hover);
        let divider = rgba(background.divider);
        let radius = theme.radius_s()[0];
        let config = &self.config;

        let mut menu = div()
            .absolute()
            .top(px(36.))
            .left(px(8.))
            .w(px(320.))
            .flex()
            .flex_col()
            .py_1()
            .rounded(px(radius))
            .border_1()
            .border_color(divider)
            .bg(rgba(background.base))
            .text_color(color)
            .text_size(px(14.))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        type Change = fn(&mut Config, &cosmic_config::Config) -> Result<bool, cosmic_config::Error>;
        let check = |menu: Div, id: &'static str, label: String, checked: bool, change: Change| {
            let mark = if checked {
                self.themed("object-select-symbolic", 16., color)
                    .unwrap_or_else(|| div().child("✓").into_any_element())
            } else {
                div().size(px(16.)).into_any_element()
            };
            menu.child(
                div()
                    .id(id)
                    .relative()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(30.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(mark)
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu_open = false;
                        this.change_config(cx, change);
                    })),
            )
        };
        let heading = |label: String| {
            div()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(divider)
                .font_weight(FontWeight::SEMIBOLD)
                .child(label)
        };

        // The settings are flipped from what is on screen now.
        menu = check(
            menu,
            "function-row",
            fl!("system-and-function-keys"),
            config.function_row,
            if config.function_row {
                |config, handler| config.set_function_row(handler, false)
            } else {
                |config, handler| config.set_function_row(handler, true)
            },
        );
        menu = check(
            menu,
            "numpad",
            fl!("numpad"),
            config.numpad,
            if config.numpad {
                |config, handler| config.set_numpad(handler, false)
            } else {
                |config, handler| config.set_numpad(handler, true)
            },
        );
        menu = menu.child(heading(fl!("appearance")));
        menu = check(
            menu,
            "theme-system",
            fl!("appearance", "match-desktop"),
            config.app_theme == AppTheme::System,
            |config, handler| config.set_app_theme(handler, AppTheme::System),
        );
        menu = check(
            menu,
            "theme-dark",
            fl!("appearance", "dark"),
            config.app_theme == AppTheme::Dark,
            |config, handler| config.set_app_theme(handler, AppTheme::Dark),
        );
        menu = check(
            menu,
            "theme-light",
            fl!("appearance", "light"),
            config.app_theme == AppTheme::Light,
            |config, handler| config.set_app_theme(handler, AppTheme::Light),
        );
        menu = menu.child(heading(fl!("launch-keyboard")));
        menu = check(
            menu,
            "gamepad-shortcut",
            fl!("launch-keyboard", "gamepad-shortcut"),
            config.gamepad_shortcut,
            if config.gamepad_shortcut {
                |config, handler| config.set_gamepad_shortcut(handler, false)
            } else {
                |config, handler| config.set_gamepad_shortcut(handler, true)
            },
        );
        menu = check(
            menu,
            "text-input",
            fl!("launch-keyboard", "text-input"),
            config.ime_activation,
            if config.ime_activation {
                |config, handler| config.set_ime_activation(handler, false)
            } else {
                |config, handler| config.set_ime_activation(handler, true)
            },
        );
        // Touches here must not reach the keys underneath.
        menu.child(on_touch_start(|_, _| true))
    }

    /// What the gamepad's buttons do, shown beside a docked keyboard.
    fn hints(&self, cx: &App) -> Div {
        let color = rgba(CosmicTheme::get(cx).background(false).on);
        let picture = |button| match gamepad_picture(button) {
            Some(path) => svg()
                .path(path)
                .size(px(16.))
                .flex_none()
                .text_color(color)
                .into_any_element(),
            None => div().size(px(16.)).into_any_element(),
        };
        let hints = [
            (Some(Button::Select), Button::Start, fl!("open-keyboard")),
            (None, Button::Select, fl!("float-keyboard")),
            (None, Button::East, fl!("close-keyboard")),
            (None, Button::RightTrigger, fl!("left-click")),
            (None, Button::LeftTrigger, fl!("right-click")),
            (None, Button::RightThumb, fl!("scroll")),
        ];
        let mut column = div().flex().flex_col().flex_1().pl_6().pt_1().gap_3();
        for (first, button, text) in hints {
            column = column.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when_some(first, |row, first| row.child(picture(first)).child("+"))
                    .child(picture(button))
                    .child(text),
            );
        }
        column
    }
}

impl Render for Osk {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let screen = (f32::from(viewport.width), f32::from(viewport.height));
        let theme = CosmicTheme::get(cx);
        let background = theme.background(false);
        let (base, on) = (rgba(background.base), rgba(background.on));
        let radius = px(theme.radius_s()[0]);
        let font = CosmicTheme::font_family(cx);

        // With the number pad the keys can be wider than a small screen.
        let scale = keys::fit(self.size.0, screen.0);
        let (width, height) = (self.size.0 * scale + 16., self.size.1);

        let mut body = div().flex().flex_1().min_h_0().justify_center();
        if self.gamepad_shown && self.docked {
            body = body
                .child(div().flex_1())
                .child(self.grid(scale, cx))
                .child(self.hints(cx));
        } else {
            body = body.child(self.grid(scale, cx));
        }

        // Registered first so that it hears of a touch after the keys and buttons.
        let this = cx.entity().downgrade();
        let background_touch = touch_surface(this, screen);

        let mut panel = div()
            .flex()
            .flex_col()
            .px_2()
            .pb_1()
            .bg(base)
            .child(background_touch)
            .child(self.top_bar(cx))
            .child(body)
            .when(self.menu_open, |panel| panel.child(self.menu(cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if this.menu_open {
                        this.menu_open = false;
                        cx.notify();
                    }
                    this.start_drag(event.position, screen, cx);
                }),
            );

        let root = div()
            .size_full()
            .font_family(font)
            .text_color(on)
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    this.drag_to(event.position, screen, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.release_mouse(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.release_mouse(cx)),
            );

        if self.docked {
            window.set_input_region(None);
            panel = panel.size_full();
            root.child(panel)
        } else {
            let (x, y) = self.floating_origin(screen);
            window.set_input_region(Some(&[Bounds {
                origin: point(px(x), px(y)),
                size: size(px(width), px(height)),
            }]));
            panel = panel
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(width))
                .h(px(height))
                .rounded(radius);
            root.child(panel)
        }
    }
}

/// An invisible layer over its parent that hears a finger land on it. Returning
/// true keeps the touch from whatever lies underneath.
fn on_touch_start(start: impl Fn(&mut Window, &mut App) -> bool + 'static) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                if phase.bubble()
                    && event.phase == TouchPhase::Started
                    && bounds.contains(&event.start_position)
                    && start(window, cx)
                {
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// The panel behind the keys: a finger there drags a floating keyboard, and the
/// lifting of any finger ends what it was doing.
fn touch_surface(this: WeakEntity<Osk>, screen: (f32, f32)) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                if !phase.bubble() {
                    return;
                }
                this.update(cx, |this, cx| match event.phase {
                    TouchPhase::Started => {
                        if !this.docked && bounds.contains(&event.start_position) {
                            window.prevent_default();
                            this.start_drag(event.start_position, screen, cx);
                        }
                    }
                    TouchPhase::Moved => this.drag_to(event.position, screen, cx),
                    TouchPhase::Ended | TouchPhase::Cancelled => this.release_touch(cx),
                })
                .ok();
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn gamepad_picture(button: Button) -> Option<&'static str> {
    Some(match button {
        Button::East => "gamepad-east-symbolic.svg",
        Button::North => "gamepad-north-symbolic.svg",
        Button::West => "gamepad-west-symbolic.svg",
        Button::LeftThumb => "gamepad-l3-symbolic.svg",
        Button::LeftTrigger => "gamepad-l1-symbolic.svg",
        Button::LeftTrigger2 => "gamepad-l2-symbolic.svg",
        Button::RightThumb => "gamepad-r3-symbolic.svg",
        Button::RightTrigger => "gamepad-r1-symbolic.svg",
        Button::RightTrigger2 => "gamepad-r2-symbolic.svg",
        Button::Select => "gamepad-select-symbolic.svg",
        Button::Start => "gamepad-start-symbolic.svg",
        _ => return None,
    })
}

fn apply_theme(theme: AppTheme, cx: &mut App) {
    let mode = match theme {
        AppTheme::Dark => Mode::Dark,
        AppTheme::Light => Mode::Light,
        AppTheme::System => Mode::System,
    };
    CosmicTheme::set_mode(mode, cx);
}

fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    if let Err(err) = handle.update(cx, |_, window, _| window.remove_window()) {
        log::warn!("failed to close the keyboard: {err:#}");
    }
}
