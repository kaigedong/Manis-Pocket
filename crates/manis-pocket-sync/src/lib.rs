mod error;
mod ffi;
pub mod network;
pub mod register;
pub mod share_server;
pub mod state;
pub mod types;

pub use error::ErrorCode;
pub use share_server::{
    ScreenGrant, ShareGrant, ShareRegistry, ShareServer, build_screen_url, build_share_url,
    configured_share_port,
};
pub use state::{SharedState, SyncCommand, SyncState};
pub use types::*;

pub use network::NetworkManager;
