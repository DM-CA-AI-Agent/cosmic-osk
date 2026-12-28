// SPDX-License-Identifier: GPL-3.0-only

//! Sends keys and pointer movement to the compositor over libei, and reports
//! when a text field wants a keyboard.
//!
//! Everything here runs on tokio and talks to the UI through a channel.

use std::os::{fd::OwnedFd, unix::net::UnixStream};

use ashpd::desktop::{
    CreateSessionOptions, PersistMode,
    remote_desktop::{
        ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
};
use futures::{StreamExt, channel::mpsc::UnboundedSender, stream::SelectAll};
use reis::{
    ei::{self, keyboard::KeyState},
    event::{DeviceCapability, EiEvent},
};
use xkbcommon::xkb;

use crate::keys::Stroke;

const DEVICE_TYPE_KEYBOARD: u32 = 1;
const DEVICE_TYPE_POINTER: u32 = 2;

pub const BUTTON_LEFT: u32 = 0x110;
pub const BUTTON_RIGHT: u32 = 0x111;

#[zbus::proxy(
    interface = "com.system76.CosmicComp.Ei",
    default_service = "com.system76.CosmicComp",
    default_path = "/com/system76/CosmicComp/Ei"
)]
trait Ei {
    async fn get_sender_socket(&self, device_types: u32) -> zbus::fdo::Result<zbus::OwnedFd>;

    #[zbus(signal)]
    async fn activated(&self, content_hint: u32, content_purpose: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deactivated(&self) -> zbus::Result<()>;
}

pub enum Event {
    Connected(reis::event::Connection),
    Ei(EiEvent),
    /// A text field gained or lost focus.
    TextInput(bool),
}

/// Connects and forwards events until the connection ends.
pub async fn run(zbus: zbus::Connection, events: UnboundedSender<Event>) -> anyhow::Result<()> {
    let mut streams = SelectAll::new();
    let context = open(zbus, &mut streams).await?;
    let (connection, ei_events) = context
        .handshake_tokio("cosmic-osk", ei::handshake::ContextType::Sender)
        .await?;
    events.unbounded_send(Event::Connected(connection))?;
    streams.push(
        ei_events
            .map(|event| event.map(Event::Ei).map_err(anyhow::Error::from))
            .boxed(),
    );
    while let Some(event) = streams.next().await {
        events.unbounded_send(event?)?;
    }
    anyhow::bail!("the input connection closed")
}

type Streams = SelectAll<futures::stream::BoxStream<'static, anyhow::Result<Event>>>;

async fn open(zbus: zbus::Connection, streams: &mut Streams) -> anyhow::Result<ei::Context> {
    // `LIBEI_SOCKET` wins, for testing and for other compositors.
    if let Some(context) = ei::Context::connect_to_env()? {
        return Ok(context);
    }

    // cosmic-comp offers a socket of its own, and says when text is focused.
    if let Ok(proxy) = EiProxy::new(&zbus).await
        && let Ok(socket) = proxy
            .get_sender_socket(DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER)
            .await
    {
        match proxy.receive_activated().await {
            Ok(signals) => streams.push(signals.map(|_| Ok(Event::TextInput(true))).boxed()),
            Err(err) => log::warn!("not told about focused text fields: {err}"),
        }
        match proxy.receive_deactivated().await {
            Ok(signals) => streams.push(signals.map(|_| Ok(Event::TextInput(false))).boxed()),
            Err(err) => log::warn!("not told about unfocused text fields: {err}"),
        }
        return Ok(ei::Context::new(UnixStream::from(OwnedFd::from(socket)))?);
    }

    log::info!("no socket from cosmic-comp, asking the desktop portal");
    let remote_desktop = RemoteDesktop::with_connection(zbus).await?;
    let session = remote_desktop
        .create_session(CreateSessionOptions::default())
        .await?;
    let options = SelectDevicesOptions::default()
        .set_devices(DeviceType::KEYBOARD)
        .set_persist_mode(PersistMode::DoNot);
    remote_desktop.select_devices(&session, options).await?;
    remote_desktop
        .start(&session, None, StartOptions::default())
        .await?;
    let fd = remote_desktop
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await?;
    Ok(ei::Context::new(UnixStream::from(fd))?)
}

/// What the keyboard keeps of the connection to type with.
#[derive(Default)]
pub struct Sender {
    connection: Option<reis::event::Connection>,
    keyboard: Option<(ei::Device, ei::Keyboard)>,
    button: Option<(ei::Device, ei::Button)>,
    pointer: Option<(ei::Device, ei::Pointer)>,
    scroll: Option<(ei::Device, ei::Scroll)>,
}

/// What an event told us that the keyboard has to act on.
pub enum Update {
    Keymap(xkb::Keymap),
    Modifiers {
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
}

impl Sender {
    pub fn connected(&mut self, connection: reis::event::Connection) {
        *self = Self {
            connection: Some(connection),
            ..Self::default()
        };
    }

    pub fn event(&mut self, event: EiEvent) -> Option<Update> {
        let connection = self.connection.as_ref()?;
        match event {
            EiEvent::SeatAdded(event) => {
                event.seat.bind_capabilities(
                    DeviceCapability::Keyboard
                        | DeviceCapability::Button
                        | DeviceCapability::Pointer
                        | DeviceCapability::Scroll,
                );
                self.flush();
                None
            }
            EiEvent::DeviceAdded(event) => {
                let device = event.device.device().clone();
                let mut keymap = None;
                let mut used = false;
                if let Some(button) = event.device.interface::<ei::Button>() {
                    self.button = Some((device.clone(), button));
                    used = true;
                }
                if let Some(pointer) = event.device.interface::<ei::Pointer>() {
                    self.pointer = Some((device.clone(), pointer));
                    used = true;
                }
                if let Some(scroll) = event.device.interface::<ei::Scroll>() {
                    self.scroll = Some((device.clone(), scroll));
                    used = true;
                }
                if let Some(keyboard) = event.device.interface::<ei::Keyboard>() {
                    self.keyboard = Some((device.clone(), keyboard));
                    used = true;
                    keymap = event.device.keymap().and_then(load_keymap);
                }
                if used {
                    device.start_emulating(0, connection.serial());
                    self.flush();
                }
                keymap.map(Update::Keymap)
            }
            EiEvent::KeyboardModifiers(event) => Some(Update::Modifiers {
                depressed: event.depressed,
                latched: event.latched,
                locked: event.locked,
                group: event.group,
            }),
            _ => None,
        }
    }

    pub fn keys(&self, strokes: &[Stroke]) {
        let Some((device, keyboard)) = &self.keyboard else {
            return;
        };
        // One frame each, so a modifier's release follows the key it applied to.
        for &(keycode, pressed) in strokes {
            keyboard.key(
                keycode.evdev(),
                if pressed {
                    KeyState::Press
                } else {
                    KeyState::Released
                },
            );
            device.frame(0, 1);
        }
        self.flush();
    }

    pub fn button(&self, button: u32, pressed: bool) {
        if let Some((device, buttons)) = &self.button {
            buttons.button(
                button,
                if pressed {
                    ei::button::ButtonState::Press
                } else {
                    ei::button::ButtonState::Released
                },
            );
            device.frame(0, 1);
            self.flush();
        }
    }

    pub fn motion(&self, dx: f32, dy: f32) {
        if let Some((device, pointer)) = &self.pointer {
            pointer.motion_relative(dx, dy);
            device.frame(0, 1);
            self.flush();
        }
    }

    pub fn scroll(&self, dx: f32, dy: f32) {
        if let Some((device, scroll)) = &self.scroll {
            scroll.scroll(dx, dy);
            device.frame(0, 1);
            self.flush();
        }
    }

    fn flush(&self) {
        if let Some(connection) = &self.connection
            && let Err(err) = connection.flush()
        {
            log::warn!("failed to send input: {err}");
        }
    }
}

fn load_keymap(keymap: &reis::event::Keymap) -> Option<xkb::Keymap> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let fd = keymap.fd.try_clone().ok()?;
    // SAFETY: the compositor hands over a sealed file of the size it says, and
    // nothing else maps or writes it while xkbcommon reads it.
    let loaded = unsafe {
        xkb::Keymap::new_from_fd(
            &context,
            fd,
            keymap.size as usize,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
    };
    match loaded {
        Ok(Some(keymap)) => Some(keymap),
        Ok(None) => {
            log::error!("the compositor's keymap does not compile");
            None
        }
        Err(err) => {
            log::error!("failed to read the compositor's keymap: {err}");
            None
        }
    }
}
