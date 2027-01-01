pub mod dispatch;
pub mod protocols;
pub mod server;
pub mod state;
pub mod syncobj;
pub mod wire;

pub mod generated {
    #![allow(unused, unused_mut)]
    #![allow(clippy::too_many_arguments)]
    include!(concat!(env!("OUT_DIR"), "/protocol_generated.rs"));
}

pub use self::server::{
    CompositorWaylandEvent, LayerSurfaceCommit, OutputConfiguration, OutputMode,
    PointerConstraintState, WaylandHost, WaylandServer, WindowBuffer, WindowKey,
};
pub use self::state::{LayerLevel, PendingClipboardPayload};
pub use self::syncobj::SyncobjPoint;
pub use noir_input_xkb::ModifierValues;

pub const DRM_FORMAT_ARGB8888: u32 = 0x34325241;
pub const DRM_FORMAT_XRGB8888: u32 = 0x34325258;
pub const DRM_FORMAT_ABGR8888: u32 = 0x34324241;
pub const DRM_FORMAT_XBGR8888: u32 = 0x34324258;
pub const DRM_FORMAT_ARGB2101010: u32 = 0x30335241;
pub const DRM_FORMAT_XRGB2101010: u32 = 0x30335258;
pub const DRM_FORMAT_ABGR2101010: u32 = 0x30334241;
pub const DRM_FORMAT_XBGR2101010: u32 = 0x30334258;
pub const DRM_FORMAT_ABGR16161616F: u32 = 0x48344241;
pub const DRM_FORMAT_XBGR16161616F: u32 = 0x48344258;

pub const WL_SHM_FORMAT_ARGB8888: u32 = 0;
pub const WL_SHM_FORMAT_XRGB8888: u32 = 1;
