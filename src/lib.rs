// SPDX-License-Identifier: GPL-3.0-only

//! The COSMIC on-screen keyboard.

use cosmic_config::CosmicConfigEntry;
use cosmic_gpui::{CosmicTheme, Instance};
use cosmic_osk_config::Config;
use futures::channel::mpsc;
use gpui::{AppContext, QuitMode};

mod assets;
mod gamepad;
mod input;
mod keys;
mod layout;
pub mod localize;
mod view;

use view::{Osk, Services};

pub fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    localize::localize();

    let (config_handler, config) = match Config::handler() {
        Ok(handler) => {
            let config = Config::get_entry(&handler).unwrap_or_else(|(errors, config)| {
                log::info!("errors loading config: {errors:?}");
                config
            });
            (Some(handler), config)
        }
        Err(err) => {
            log::error!("failed to create config handler: {err}");
            (None, Config::default())
        }
    };
    let subcommand = std::env::args().nth(1);

    // D-Bus and input emulation run on tokio; the UI runs on GPUI.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let _guard = runtime.enter();

    let (session, activations) = match runtime.block_on(cosmic_gpui::single_instance(
        Config::ID,
        subcommand.as_deref(),
    ))? {
        Instance::Forwarded => return Ok(()),
        Instance::Primary(session, activations) => (session, activations),
    };

    let (input_events, input) = mpsc::unbounded();
    let zbus = session.clone();
    runtime.spawn(async move {
        if let Err(err) = input::run(zbus, input_events).await {
            log::error!("cannot type: {err:#}");
        }
    });
    let (pad_events, pads) = mpsc::unbounded();
    gamepad::listen(pad_events);

    gpui_platform::application()
        .with_assets(assets::Assets)
        // Nothing is on screen until something asks for the keyboard.
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            CosmicTheme::init(cx);
            CosmicTheme::follow_changes(cx);
            let services = Services {
                activations,
                input,
                pads,
                // Held so that the D-Bus name stays ours.
                session,
            };
            let osk = cx.new(|cx| Osk::new(config_handler, config, services, cx));
            if let Some(subcommand) = subcommand {
                osk.update(cx, |osk, cx| osk.subcommand(&subcommand, cx));
            }
            cx.on_window_closed({
                let osk = osk.downgrade();
                move |cx, id| {
                    osk.update(cx, |osk, cx| osk.window_closed(id, cx)).ok();
                }
            })
            .detach();
            cx.set_global(Running(osk));
        });
    Ok(())
}

struct Running(#[allow(dead_code)] gpui::Entity<Osk>);

impl gpui::Global for Running {}
