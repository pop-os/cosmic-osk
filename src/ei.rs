// SPDX-License-Identifier: GPL-3.0-only

use ashpd::desktop::{
    CreateSessionOptions, PersistMode,
    remote_desktop::{
        ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
};
use cosmic::iced::futures::{self, FutureExt, StreamExt, future};
use cosmic::{
    action::{self, Action},
    iced::futures::stream::SelectAll,
};
use reis::ei;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::time::Duration;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ContentHint, ContentPurpose,
};

use crate::Message;

const DEVICE_TYPE_KEYBOARD: u32 = 1;
const DEVICE_TYPE_POINTER: u32 = 2;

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

#[derive(Debug, Clone)]
pub enum Msg {
    Connection(reis::event::Connection),
    Disconnected,
    Event(reis::event::EiEvent),
}

pub fn stream(
    zbus: zbus::Connection,
) -> impl futures::stream::Stream<Item = Action<Message>> + Send {
    async {
        let mut select_all = SelectAll::new();
        let conn = open_connection(zbus.clone(), Some(&mut select_all)).await;
        select_all.push(Box::new(connections(zbus, conn).boxed()));
        select_all
    }
    .flatten_stream()
}

fn connections(
    zbus: zbus::Connection,
    conn: ei::Context,
) -> impl futures::stream::Stream<Item = Action<Message>> + Send {
    futures::stream::unfold(Some(conn), move |conn| {
        let zbus = zbus.clone();
        async move {
            let conn = match conn {
                Some(conn) => conn,
                None => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    open_connection(zbus, None).await
                }
            };
            // TODO Exit process on error or end of stream?
            let (connection, events) = match conn
                .handshake_tokio("cosmic-osk", ei::handshake::ContextType::Sender)
                .await
            {
                Ok(handshake) => handshake,
                Err(err) => {
                    log::error!("EI handshake failed: {err}");
                    return None;
                }
            };
            let events = futures::stream::once(future::ready(Msg::Connection(connection)))
                .chain(events.scan((), |(), event| {
                    future::ready(match event {
                        Ok(event) => Some(Msg::Event(event)),
                        Err(err) => {
                            log::error!("EI connection failed: {err}");
                            None
                        }
                    })
                }))
                .chain(futures::stream::once(future::ready(Msg::Disconnected)))
                .map(|msg| action::app(Message::Ei(msg)));
            Some((events, None))
        }
    })
    .flatten()
}

async fn open_connection(
    zbus: zbus::Connection,
    select_all: Option<
        &mut SelectAll<Box<dyn futures::stream::Stream<Item = Action<Message>> + Send + Unpin>>,
    >,
) -> ei::Context {
    // If `LIBEI_SOCKET` env var is set, try to use that
    if let Some(context) = ei::Context::connect_to_env().unwrap() {
        context
    } else {
        // Connect to cosmic-comp using `com.system76.CosmicComp.Ei` directly
        if let Ok(proxy) = EiProxy::new(&zbus).await
            && let Ok(socket) = proxy
                .get_sender_socket(DEVICE_TYPE_KEYBOARD | DEVICE_TYPE_POINTER)
                .await
        {
            if let Some(select_all) = select_all {
                match proxy.receive_activated().await {
                    Ok(stream) => select_all.push(Box::new(stream.map(|x| {
                        // TODO: use content hint and purpose
                        let (_content_hint, _content_purpose) = match x.args() {
                            Ok(args) => (
                                match ContentHint::from_bits(args.content_hint) {
                                    Some(some) => some,
                                    None => {
                                        log::warn!(
                                            "failed to parse activated content hint {:#x}",
                                            args.content_hint
                                        );
                                        ContentHint::None
                                    }
                                },
                                match ContentPurpose::try_from(args.content_purpose) {
                                    Ok(ok) => ok,
                                    Err(err) => {
                                        log::warn!(
                                            "failed to parse activated content purpose {:#x}: {:?}",
                                            args.content_purpose,
                                            err
                                        );
                                        ContentPurpose::Normal
                                    }
                                },
                            ),
                            Err(err) => {
                                log::warn!("failed to parse activated args: {:?}", err);
                                (ContentHint::None, ContentPurpose::Normal)
                            }
                        };
                        action::app(Message::ImActive { active: true })
                    }))),
                    Err(err) => {
                        log::warn!(
                            "failed to receive activated signal from cosmic-comp: {:?}",
                            err
                        );
                    }
                }

                match proxy.receive_deactivated().await {
                    Ok(stream) => {
                        select_all.push(Box::new(
                            stream.map(|_| action::app(Message::ImActive { active: false })),
                        ));
                    }
                    Err(err) => {
                        log::warn!(
                            "failed to receive deactivated signal from cosmic-comp: {:?}",
                            err
                        );
                    }
                }
            }

            let stream = UnixStream::from(OwnedFd::from(socket));
            ei::Context::new(stream).unwrap()
        } else {
            // For other compositors, try portal
            eprintln!("Unable to find ei socket. Trying xdg desktop portal.");
            let remote_desktop = RemoteDesktop::with_connection(zbus).await.unwrap();
            let session = remote_desktop
                .create_session(CreateSessionOptions::default())
                .await
                .unwrap();
            let options = SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD)
                .set_persist_mode(PersistMode::DoNot);
            remote_desktop
                .select_devices(&session, options)
                .await
                .unwrap();
            remote_desktop
                .start(&session, None, StartOptions::default())
                .await
                .unwrap();
            let fd = remote_desktop
                .connect_to_eis(&session, ConnectToEISOptions::default())
                .await
                .unwrap();
            let stream = UnixStream::from(fd);
            ei::Context::new(stream).unwrap()
        }
    }
}
