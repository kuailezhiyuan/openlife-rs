//! Cross-platform USB host for Android phones (AOA), OpenLife gadgets, and composite accessories.

mod discovery;
mod open;
mod reconnect;
mod transport;

pub use crate::aoa::{AoaIdentity, EXIT_FRAME};
pub use reconnect::{connect_with_retry, ReconnectPolicy};

use anyhow::Result;
use openlife_proto::transport::Transport;
use std::{
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};
use tokio::sync::mpsc;

/// Severity level for live USB discovery and AOA progress logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbLogLevel {
    Info,
    Success,
    Warn,
    Error,
}

/// Progress update emitted during USB bus scanning and AOA negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbLog {
    pub level: UsbLogLevel,
    pub message: String,
}

/// Options for discovering and opening a USB CarLife accessory.
#[derive(Debug, Clone)]
pub struct UsbConfig {
    /// Optional USB serial number to disambiguate multiple devices.
    pub serial: Option<String>,
    /// Allow sending AOA control transfers to non-accessory devices.
    pub allow_aoa_switch: bool,
    /// Six AOA identity strings presented to the phone before switching.
    pub identity: AoaIdentity,
    /// Probe `AOA_GET_PROTOCOL (51)` during discovery when `allow_aoa_switch` is
    /// enabled without a serial, so non-Android USB devices (e.g. iPhones) are ignored.
    pub probe_aoa_protocol: bool,
    /// Reset an already-enumerated AOA device before handshaking when
    /// `allow_aoa_switch` is enabled so Android exits stale AOA sessions cleanly.
    pub reset_stale_accessory: bool,
    /// Send the 8-byte AOA exit frame (`0xFFFF_FFFF`, length `0`) on disconnect.
    pub exit_on_close: bool,
    /// Issue a USB port reset on close (implied when `allow_aoa_switch` is enabled).
    pub reset_on_close: bool,
    /// Delay after AOA re-enumeration for Android to launch CarLife and open `/dev/usb_accessory`.
    pub post_switch_delay: Duration,
    /// Timeout waiting for the device to re-enumerate as `18d1:2d00`..=`2d05`.
    pub aoa_timeout: Duration,
    /// Elapsed time after AOA switch before accepting a single accessory whose
    /// serial changed or disappeared during re-enumeration.
    pub serial_fallback_after: Duration,
    /// Timeout waiting to claim the `ff/ff/00` bulk interface.
    pub claim_timeout: Duration,
    /// Timeout draining stale bytes from a reused accessory gadget.
    pub drain_timeout: Duration,
    /// Optional channel receiving human-readable USB AOA negotiation logs.
    pub log: Option<mpsc::UnboundedSender<UsbLog>>,
    /// Optional cooperative cancellation flag polled during discovery/AOA waits.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl UsbConfig {
    pub fn from_serial(serial: Option<&str>) -> Self {
        Self {
            serial: serial.map(str::to_owned),
            allow_aoa_switch: serial.is_some(),
            ..Default::default()
        }
    }
}

impl Default for UsbConfig {
    fn default() -> Self {
        Self {
            serial: None,
            allow_aoa_switch: false,
            identity: AoaIdentity::default(),
            probe_aoa_protocol: true,
            reset_stale_accessory: true,
            exit_on_close: true,
            reset_on_close: false,
            post_switch_delay: Duration::from_millis(1500),
            aoa_timeout: Duration::from_secs(12),
            serial_fallback_after: Duration::from_secs(4),
            claim_timeout: Duration::from_millis(1200),
            drain_timeout: Duration::from_secs(2),
            log: None,
            cancel: None,
        }
    }
}

fn emit_log(
    sink: Option<&mpsc::UnboundedSender<UsbLog>>,
    level: UsbLogLevel,
    message: impl Into<String>,
) {
    let message = message.into();
    match level {
        UsbLogLevel::Error => tracing::warn!("{message}"),
        UsbLogLevel::Warn | UsbLogLevel::Success | UsbLogLevel::Info => tracing::info!("{message}"),
    }
    if let Some(tx) = sink {
        let _ = tx.send(UsbLog { level, message });
    }
}

/// Open a unique accessory. Supplying a serial also permits an AOA switch on
/// the matching phone or `1d6b:0104` box.
pub async fn connect(serial: Option<&str>) -> Result<impl Transport> {
    connect_with(UsbConfig::from_serial(serial)).await
}

/// Open a USB CarLife accessory using explicit discovery and AOA settings.
pub async fn connect_with(config: UsbConfig) -> Result<impl Transport> {
    let opened = tokio::task::spawn_blocking(move || open::open(&config)).await??;
    Ok(transport::nusb_transport(
        opened.device,
        opened.interface,
        opened.ep_in,
        opened.ep_out,
        opened.exit_on_close,
        opened.reset_on_close,
    ))
}

#[cfg(test)]
#[path = "../tests/unit/host_selection.rs"]
mod tests;
