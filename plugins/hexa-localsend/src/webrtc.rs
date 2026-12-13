//! Future WAN / WebRTC transport seam (gated behind `--features webrtc`).
//! Zero changes to `hexa-agent` are needed when WAN signaling & data channels are enabled here.

#[cfg(feature = "webrtc")]
pub mod wan {
    /// Placeholder trait for future WebRTC signaling and peer data-channel transport.
    #[allow(dead_code)]
    pub trait WanTransport: Send + Sync {
        fn signaling_url(&self) -> &str;
    }
}
