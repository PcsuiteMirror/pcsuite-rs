//! `pcsuite-core` — session orchestration that ties crypto + proto + net into the
//! end-to-end flow, exposed as a small boundary-agnostic API:
//!
//! 1. [`connect::register`] — run ConnectFlow on 10191 to register a self-made
//!    token, returning once the phone opens its 10380 control service.
//! 2. [`screen::Screen`] — open the control + mirror WebSockets and deliver raw
//!    HEVC frame bytes over an async channel (no decoding — that's the frontend's
//!    job). `Screen::next_frame().await` yields each frame.
//!
//! No UI, no FFI, no decode: a frontend (FFI lib, IPC daemon, …) can wrap this.

pub mod adb;
pub mod backup;
pub mod clipboard;
pub mod cloud;
pub mod cloudshare;
pub mod config;
pub mod connect;
pub mod device;
pub mod filetrans;
pub mod mdfs;
pub mod notify;
pub mod pair;
pub mod presence;
pub mod screen;
pub mod session;
pub mod share;
pub mod usb;
pub mod vdfs;
pub mod verify;
pub mod wsconn;

pub use clipboard::{run_clipboard, ClipLink, ClipboardBackend, ClipboardConfig};
pub use cloud::{Account, CloudDevice, ConnectCenter, PhoneTarget};
pub use connect::{
    presence_once, register, ConnectAnswer, PresenceConfig, RegisterConfig, Registration,
    UpgradeRequest,
};
pub use device::DeviceInfo;
pub use filetrans::{FileTransConfig, FileTransEvent};
pub use mdfs::{Entry as FileEntry, ListKind};
pub use notify::{run_notify, NotifyConfig};
pub use pair::{qr_url, wait_for_phone, PhoneNotify};
pub use presence::PresenceBeacon;
pub use screen::{AppDisplay, InputHandle, Screen};
pub use session::{pre_ws_probe, AppWindowStream, ControlHandle, DeadReason, ScreenStream, Session};
pub use share::{ShareConfig, ShareReceiver};
pub use usb::{UsbConfig, UsbLink, UsbSession};
pub use verify::{run_verify, VerifyConfig};

// Re-exports so frontends/CLIs depend only on this crate.
pub use pcsuite_proto::input::{MouseAction, MouseButton};
pub use pcsuite_proto::notify::Notification;
pub use pcsuite_proto::screen::{parse_connect_center, AppWindow, ConnectCenterMsg, ScreenParams};
pub use pcsuite_proto::PcIdentity;
