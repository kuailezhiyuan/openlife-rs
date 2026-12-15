//! USB host for Android phones (AOA), OpenLife gadgets, and composite accessories.
mod aoa;
mod bulk;
mod discovery;
mod reconnect;

pub use aoa::AoaIdentity;
pub use reconnect::{connect_with_retry, ReconnectPolicy};

use anyhow::{ensure, Context, Result};
use aoa::AoaControl;
use discovery::{InterfaceCandidate, UsbDeviceCandidate, UsbFilter};
use openlife_proto::transport::Transport;
use rusb::{DeviceHandle, GlobalContext, TransferType};
use std::time::{Duration, Instant};

type Handle = DeviceHandle<GlobalContext>;
const CONTROL: Duration = Duration::from_secs(2);

/// Options for discovering and opening a USB CarLife accessory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbConfig {
    /// Optional USB serial number to disambiguate multiple devices.
    pub serial: Option<String>,
    /// Allow sending AOA control transfers to non-accessory devices.
    pub allow_aoa_switch: bool,
    /// Six AOA identity strings presented to the phone before switching.
    pub identity: AoaIdentity,
    /// Timeout waiting for the device to re-enumerate as `18d1:2d00`/`2d01`.
    pub aoa_timeout: Duration,
    /// Elapsed time after AOA switch before accepting a single accessory whose
    /// serial changed or disappeared during re-enumeration.
    pub serial_fallback_after: Duration,
    /// Timeout waiting to claim the `ff/ff/00` bulk interface.
    pub claim_timeout: Duration,
    /// Timeout draining stale bytes from a persistent `0x2d01` gadget.
    pub drain_timeout: Duration,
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
            aoa_timeout: Duration::from_secs(12),
            serial_fallback_after: Duration::from_secs(4),
            claim_timeout: Duration::from_millis(1200),
            drain_timeout: CONTROL,
        }
    }
}

/// Open a unique accessory. Supplying a serial also permits an AOA switch on
/// the matching phone or `1d6b:0104` box.
pub async fn connect(serial: Option<&str>) -> Result<impl Transport> {
    connect_with(UsbConfig::from_serial(serial)).await
}

/// Open a USB CarLife accessory using explicit discovery and AOA settings.
pub async fn connect_with(config: UsbConfig) -> Result<impl Transport> {
    let (handle, input, output) =
        tokio::task::spawn_blocking(move || open(&config)).await??;
    Ok(bulk::transport(handle, input, output))
}

struct RusbAoa<'a>(&'a Handle);

impl AoaControl for RusbAoa<'_> {
    fn get_protocol(&self) -> Result<u16> {
        let mut version = [0; 2];
        let n = self
            .0
            .read_control(0xc0, 51, 0, 0, &mut version, CONTROL)
            .context("AOA GET_PROTOCOL")?;
        ensure!(n == 2, "short AOA GET_PROTOCOL response");
        Ok(u16::from_le_bytes(version))
    }

    fn send_string(&self, index: u16, value: &str) -> Result<()> {
        let payload = format!("{value}\0");
        let n = self
            .0
            .write_control(0x40, 52, 0, index, payload.as_bytes(), CONTROL)
            .with_context(|| format!("AOA SEND_STRING {index}"))?;
        ensure!(n == payload.len(), "short AOA string write at {index}");
        Ok(())
    }

    fn start_accessory(&self) -> Result<()> {
        self.0
            .write_control(0x40, 53, 0, 0, &[], CONTROL)
            .context("AOA START")?;
        Ok(())
    }
}

struct ScannedDevice {
    info: UsbDeviceCandidate,
    handle: Handle,
}

fn scan_candidates(allow_switch: bool) -> Result<Vec<ScannedDevice>> {
    let mut out = Vec::new();
    let mut busy_accessory: Option<anyhow::Error> = None;
    for device in rusb::devices()?.iter() {
        let desc = match device.device_descriptor() {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!("skipping USB device with unreadable descriptor: {e}");
                continue;
            }
        };
        if !aoa::is_candidate(
            desc.vendor_id(),
            desc.product_id(),
            desc.class_code(),
            allow_switch,
        ) {
            continue;
        }
        let interface_classes: Vec<u8> = device
            .active_config_descriptor()
            .or_else(|_| device.config_descriptor(0))
            .map(|cfg| {
                cfg.interfaces()
                    .flat_map(|iface| iface.descriptors().map(|alt| alt.class_code()))
                    .collect()
            })
            .unwrap_or_default();
        if !aoa::is_accessory(desc.vendor_id(), desc.product_id())
            && discovery::is_peripheral_interface_classes(&interface_classes)
        {
            continue;
        }
        let handle = match device.open() {
            Ok(h) => h,
            Err(e @ (rusb::Error::Access | rusb::Error::NotSupported))
                if aoa::is_accessory(desc.vendor_id(), desc.product_id()) =>
            {
                if busy_accessory.is_none() {
                    busy_accessory = Some(anyhow::Error::new(e).context(format!(
                        "USB accessory {:04x}:{:04x} is busy or inaccessible (close adb or other holders)",
                        desc.vendor_id(),
                        desc.product_id()
                    )));
                }
                continue;
            }
            Err(e @ (rusb::Error::Access | rusb::Error::NotSupported | rusb::Error::NoDevice)) => {
                tracing::debug!(
                    "skipping unopenable USB {:04x}:{:04x}: {e}",
                    desc.vendor_id(),
                    desc.product_id()
                );
                continue;
            }
            Err(e) => return Err(e).context("open USB device"),
        };
        let serial = if desc.serial_number_string_index().is_some() {
            handle
                .read_languages(CONTROL)
                .ok()
                .and_then(|langs| langs.first().copied())
                .and_then(|lang| handle.read_serial_number_string(lang, &desc, CONTROL).ok())
        } else {
            None
        };
        out.push(ScannedDevice {
            info: UsbDeviceCandidate {
                vid: desc.vendor_id(),
                pid: desc.product_id(),
                device_class: desc.class_code(),
                bus: device.bus_number(),
                address: device.address(),
                serial,
                interface_classes,
            },
            handle,
        });
    }
    if out.is_empty() {
        if let Some(err) = busy_accessory {
            return Err(err);
        }
    }
    Ok(out)
}

fn open(config: &UsbConfig) -> Result<(Handle, u8, u8)> {
    let filter = UsbFilter {
        serial: config.serial.clone(),
        allow_aoa_switch: config.allow_aoa_switch,
    };
    let scanned = scan_candidates(config.allow_aoa_switch)?;
    let infos: Vec<UsbDeviceCandidate> = scanned.iter().map(|s| s.info.clone()).collect();
    let selection = discovery::select_device(&infos, &filter)?;
    let needs_switch = selection.needs_aoa_switch;
    let chosen = scanned
        .into_iter()
        .nth(selection.index)
        .context("selected USB device missing")?;

    let handle = if needs_switch {
        aoa::request_accessory_with(&RusbAoa(&chosen.handle), &config.identity)?;
        drop(chosen);
        let start = Instant::now();
        let deadline = start + config.aoa_timeout;
        loop {
            std::thread::sleep(Duration::from_millis(150));
            let re_scanned = scan_candidates(false)?;
            let re_infos: Vec<UsbDeviceCandidate> =
                re_scanned.iter().map(|s| s.info.clone()).collect();
            let allow_fallback = start.elapsed() >= config.serial_fallback_after;
            if let Some(idx) = discovery::match_reenumerated_accessory(
                &re_infos,
                config.serial.as_deref(),
                allow_fallback,
            )? {
                break re_scanned
                    .into_iter()
                    .nth(idx)
                    .context("reenumerated USB accessory missing")?
                    .handle;
            }
            ensure!(
                Instant::now() < deadline,
                "AOA requested but matching USB accessory did not appear"
            );
        }
    } else {
        chosen.handle
    };

    let usb_config = handle.device().active_config_descriptor()?;
    let mut interfaces = Vec::new();
    for interface in usb_config.interfaces() {
        for alt in interface.descriptors() {
            let bulk_endpoints = alt
                .endpoint_descriptors()
                .filter(|ep| ep.transfer_type() == TransferType::Bulk)
                .map(|ep| ep.address())
                .collect();
            interfaces.push(InterfaceCandidate {
                interface_number: alt.interface_number(),
                alternate_setting: alt.setting_number(),
                class_code: alt.class_code(),
                sub_class_code: alt.sub_class_code(),
                protocol_code: alt.protocol_code(),
                bulk_endpoints,
            });
        }
    }
    let selected = discovery::select_accessory_interface(&interfaces)?;

    let deadline = Instant::now() + config.claim_timeout;
    loop {
        match handle.claim_interface(selected.interface_number) {
            Ok(()) => break,
            Err(e @ rusb::Error::Busy) if Instant::now() < deadline => {
                tracing::debug!(
                    "waiting for previous USB interface {} to close: {e}",
                    selected.interface_number
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e).context("claim USB accessory interface"),
        }
    }
    if selected.alternate_setting != 0 {
        handle.set_alternate_setting(selected.interface_number, selected.alternate_setting)?;
    }
    if !needs_switch && handle.device().device_descriptor()?.product_id() == 0x2d01 {
        // A prior host can exit mid-frame while the composite gadget stays up.
        let mut buf = vec![0; 65536];
        let deadline = Instant::now() + config.drain_timeout;
        loop {
            match handle.read_bulk(selected.input_endpoint, &mut buf, Duration::from_millis(40)) {
                Ok(n) => tracing::debug!("discarded {n} stale USB bytes before VERSION"),
                Err(e @ rusb::Error::Timeout) => {
                    tracing::trace!("USB input idle before VERSION: {e}");
                    break;
                }
                Err(e) => return Err(e).context("drain previous USB session"),
            }
            ensure!(
                Instant::now() < deadline,
                "previous USB session still streaming"
            );
        }
    }
    Ok((handle, selected.input_endpoint, selected.output_endpoint))
}

#[cfg(test)]
#[path = "../tests/usb/selection.rs"]
mod tests;
