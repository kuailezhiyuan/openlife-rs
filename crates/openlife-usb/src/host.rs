//! Cross-platform USB host for Android phones (AOA), OpenLife gadgets, and composite accessories.

mod discovery;
mod reconnect;
mod transport;

pub use crate::aoa::{AoaIdentity, EXIT_FRAME};
pub use reconnect::{connect_with_retry, ReconnectPolicy};
pub use transport::aoa_transport;

use crate::aoa::{self, AoaControl};
use anyhow::{ensure, Context, Result};
use discovery::{InterfaceCandidate, UsbDeviceCandidate, UsbFilter};
use nusb::{
    descriptors::TransferType,
    transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError},
    Device, ErrorKind, MaybeFuture,
};
use openlife_proto::transport::Transport;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const CONTROL: Duration = Duration::from_secs(2);
const PROBE_CONTROL: Duration = Duration::from_millis(500);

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
            drain_timeout: CONTROL,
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

struct OpenedAccessory {
    device: Device,
    interface: nusb::Interface,
    ep_in: nusb::Endpoint<Bulk, In>,
    ep_out: nusb::Endpoint<Bulk, Out>,
    exit_on_close: bool,
    reset_on_close: bool,
}

/// Open a USB CarLife accessory using explicit discovery and AOA settings.
pub async fn connect_with(config: UsbConfig) -> Result<impl Transport> {
    let opened = tokio::task::spawn_blocking(move || open(&config)).await??;
    Ok(transport::nusb_transport(
        opened.device,
        opened.interface,
        opened.ep_in,
        opened.ep_out,
        opened.exit_on_close,
        opened.reset_on_close,
    ))
}

fn ensure_not_cancelled(config: &UsbConfig) -> Result<()> {
    ensure!(
        !config
            .cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire)),
        "USB connection cancelled"
    );
    Ok(())
}

fn sleep_cancellable(config: &UsbConfig, duration: Duration) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        ensure_not_cancelled(config)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

struct NusbAoa<'a>(&'a Device);

impl NusbAoa<'_> {
    fn get_protocol_with_timeout(&self, timeout: Duration) -> Result<u16> {
        let ctl = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: 51,
            value: 0,
            index: 0,
            length: 2,
        };
        #[cfg(not(target_os = "windows"))]
        let data = self
            .0
            .control_in(ctl, timeout)
            .wait()
            .context("AOA GET_PROTOCOL")?;
        #[cfg(target_os = "windows")]
        let data = self
            .0
            .claim_interface(0)
            .wait()?
            .control_in(ctl, timeout)
            .wait()
            .context("AOA GET_PROTOCOL")?;
        ensure!(data.len() >= 2, "short AOA GET_PROTOCOL response");
        Ok(u16::from_le_bytes([data[0], data[1]]))
    }

    fn control_out_vendor(&self, req: u8, index: u16, data: &[u8]) -> Result<()> {
        let ctl = ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: req,
            value: 0,
            index,
            data,
        };
        #[cfg(not(target_os = "windows"))]
        self.0.control_out(ctl, CONTROL).wait()?;
        #[cfg(target_os = "windows")]
        self.0
            .claim_interface(0)
            .wait()?
            .control_out(ctl, CONTROL)
            .wait()?;
        Ok(())
    }
}

impl AoaControl for NusbAoa<'_> {
    fn get_protocol(&self) -> Result<u16> {
        self.get_protocol_with_timeout(CONTROL)
    }

    fn send_string(&self, index: u16, value: &str) -> Result<()> {
        let payload = format!("{value}\0");
        self.control_out_vendor(52, index, payload.as_bytes())
            .with_context(|| format!("AOA SEND_STRING {index}"))
    }

    fn start_accessory(&self) -> Result<()> {
        self.control_out_vendor(53, 0, &[]).context("AOA START")
    }
}

struct ScannedDevice {
    info: UsbDeviceCandidate,
    device: Device,
    aoa_version: Option<u16>,
}

fn device_bus_num(dev_info: &nusb::DeviceInfo) -> u8 {
    #[cfg(target_os = "linux")]
    {
        dev_info.busnum()
    }
    #[cfg(not(target_os = "linux"))]
    {
        dev_info.bus_id().parse::<u8>().unwrap_or(0)
    }
}

fn scan_candidates(allow_switch: bool, probe_aoa: bool) -> Result<(Vec<ScannedDevice>, usize)> {
    let mut out = Vec::new();
    let mut busy_accessory: Option<anyhow::Error> = None;
    let devices: Vec<_> = nusb::list_devices().wait()?.collect();
    let total_devices = devices.len();
    for dev_info in devices {
        let vid = dev_info.vendor_id();
        let pid = dev_info.product_id();
        let class = dev_info.class();
        if !aoa::is_candidate(vid, pid, class, allow_switch) {
            continue;
        }
        let is_aoa = aoa::is_accessory(vid, pid);
        let interface_classes: Vec<u8> = dev_info.interfaces().map(|i| i.class()).collect();
        if !is_aoa && discovery::is_peripheral_interface_classes(&interface_classes) {
            continue;
        }
        let device = match dev_info.open().wait() {
            Ok(d) => d,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::Busy | ErrorKind::Unsupported
                ) && (is_aoa || allow_switch) =>
            {
                if busy_accessory.is_none() {
                    busy_accessory = Some(anyhow::Error::new(e).context(format!(
                        "USB device {vid:04x}:{pid:04x} is busy or inaccessible (close adb or other holders)"
                    )));
                }
                continue;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::PermissionDenied
                        | ErrorKind::Busy
                        | ErrorKind::Unsupported
                        | ErrorKind::Disconnected
                        | ErrorKind::NotFound
                ) =>
            {
                tracing::debug!("skipping unopenable USB {vid:04x}:{pid:04x}: {e}");
                continue;
            }
            Err(e) => return Err(e).context("open USB device"),
        };
        let mut probed_version = None;
        let aoa_supported = if !is_aoa && probe_aoa {
            match NusbAoa(&device).get_protocol_with_timeout(PROBE_CONTROL) {
                Ok(v) => {
                    probed_version = (v >= 1).then_some(v);
                    if v < 1 {
                        tracing::debug!(
                            "skipping non-AOA USB device {vid:04x}:{pid:04x} (version={v})"
                        );
                    }
                    Some(v >= 1)
                }
                Err(e) => {
                    tracing::debug!("skipping non-AOA USB device {vid:04x}:{pid:04x}: {e}");
                    Some(false)
                }
            }
        } else {
            None
        };
        let serial = dev_info
            .serial_number()
            .map(str::to_owned)
            .or_else(|| dev_info.get_serial_number_string().wait().ok().flatten());
        out.push(ScannedDevice {
            info: UsbDeviceCandidate {
                vid,
                pid,
                device_class: class,
                bus: device_bus_num(&dev_info),
                address: dev_info.device_address(),
                serial,
                interface_classes,
                aoa_supported,
            },
            device,
            aoa_version: probed_version,
        });
    }
    if out.is_empty() {
        if let Some(err) = busy_accessory {
            return Err(err);
        }
    }
    Ok((out, total_devices))
}

fn select_scanned(config: &UsbConfig) -> Result<(ScannedDevice, bool, usize)> {
    let filter = UsbFilter {
        serial: config.serial.clone(),
        allow_aoa_switch: config.allow_aoa_switch,
    };
    let probe_aoa = config.allow_aoa_switch && config.probe_aoa_protocol && config.serial.is_none();
    let (scanned, total_devices) = scan_candidates(config.allow_aoa_switch, probe_aoa)?;
    let infos: Vec<UsbDeviceCandidate> = scanned.iter().map(|s| s.info.clone()).collect();
    let selection = discovery::select_device(&infos, &filter)?;
    let chosen = scanned
        .into_iter()
        .nth(selection.index)
        .context("selected USB device missing")?;
    Ok((chosen, selection.needs_aoa_switch, total_devices))
}

fn wait_for_reenumerated_descriptor(config: &UsbConfig, deadline: Instant) -> Result<(u16, u16)> {
    loop {
        ensure_not_cancelled(config)?;
        for dev_info in nusb::list_devices().wait()? {
            if aoa::is_accessory(dev_info.vendor_id(), dev_info.product_id()) {
                return Ok((dev_info.vendor_id(), dev_info.product_id()));
            }
        }
        ensure!(
            Instant::now() < deadline,
            "AOA requested but matching USB accessory did not appear"
        );
        sleep_cancellable(config, Duration::from_millis(100))?;
    }
}

fn wait_for_reenumerated_accessory(
    config: &UsbConfig,
    start: Instant,
    deadline: Instant,
    allow_fallback_immediately: bool,
) -> Result<ScannedDevice> {
    loop {
        ensure_not_cancelled(config)?;
        let (re_scanned, _) = scan_candidates(false, false)?;
        let re_infos: Vec<UsbDeviceCandidate> = re_scanned.iter().map(|s| s.info.clone()).collect();
        let allow_fallback =
            allow_fallback_immediately || start.elapsed() >= config.serial_fallback_after;
        if let Some(idx) = discovery::match_reenumerated_accessory(
            &re_infos,
            config.serial.as_deref(),
            allow_fallback,
        )? {
            return re_scanned
                .into_iter()
                .nth(idx)
                .context("reenumerated USB accessory missing");
        }
        ensure!(
            Instant::now() < deadline,
            "AOA requested but matching USB accessory did not appear"
        );
        sleep_cancellable(config, Duration::from_millis(150))?;
    }
}

fn open(config: &UsbConfig) -> Result<OpenedAccessory> {
    ensure_not_cancelled(config)?;
    let log = config.log.as_ref();
    emit_log(
        log,
        UsbLogLevel::Info,
        if config.allow_aoa_switch {
            "正在启动 USB AOA 模式，扫描 USB 总线与 Android 设备..."
        } else {
            "正在扫描已就绪的 USB CarLife 配件..."
        },
    );
    let (mut chosen, mut needs_switch, total_devices) = select_scanned(config)?;
    emit_log(
        log,
        UsbLogLevel::Info,
        format!("正在扫描 USB 总线，共检测到 {total_devices} 个 USB 设备"),
    );

    if !needs_switch && config.allow_aoa_switch && config.reset_stale_accessory {
        emit_log(
            log,
            UsbLogLevel::Warn,
            format!(
                "检测到设备处于残留 AOA 模式 (VID=0x{:04x} PID=0x{:04x})，正在触发复位重拉起...",
                chosen.info.vid, chosen.info.pid
            ),
        );
        if let Err(err) = chosen.device.reset().wait() {
            tracing::debug!("stale AOA USB reset failed: {err}");
        }
        drop(chosen);
        sleep_cancellable(config, config.post_switch_delay)?;
        (chosen, needs_switch, _) = select_scanned(config)?;
    }

    let device = if needs_switch {
        let ver_note = chosen
            .aoa_version
            .map(|v| format!(" AOA_Version={v}"))
            .unwrap_or_default();
        emit_log(
            log,
            UsbLogLevel::Success,
            format!(
                "发现支持 AOA 协议的 Android 设备 (VID=0x{:04x} PID=0x{:04x}{ver_note})",
                chosen.info.vid, chosen.info.pid
            ),
        );
        emit_log(
            log,
            UsbLogLevel::Info,
            format!(
                "正在发送 52/53 号指令 ({} / {})，触发手机端拉起 CarLife...",
                config.identity.manufacturer, config.identity.model
            ),
        );
        aoa::request_accessory_with(&NusbAoa(&chosen.device), &config.identity)?;
        drop(chosen);
        emit_log(
            log,
            UsbLogLevel::Info,
            format!(
                "等待 Android 手机 USB 重枚举 (最长 {} 秒)...",
                config.aoa_timeout.as_secs()
            ),
        );
        let start = Instant::now();
        let deadline = start + config.aoa_timeout;
        sleep_cancellable(config, Duration::from_millis(150))?;
        let (vid, pid) = wait_for_reenumerated_descriptor(config, deadline)?;
        emit_log(
            log,
            UsbLogLevel::Success,
            format!("手机已切换至 AOA 配件模式！(VID=0x{vid:04x} PID=0x{pid:04x})"),
        );
        if !config.post_switch_delay.is_zero() {
            sleep_cancellable(config, config.post_switch_delay)?;
        }
        // Open only once after post_switch_delay so transient macOS re-enumeration settles first.
        wait_for_reenumerated_accessory(
            config,
            start,
            Instant::now() + config.aoa_timeout.max(Duration::from_secs(3)),
            true,
        )?
        .device
    } else {
        emit_log(
            log,
            UsbLogLevel::Success,
            format!(
                "检测到已处于 AOA 配件模式的设备 (VID=0x{:04x} PID=0x{:04x})",
                chosen.info.vid, chosen.info.pid
            ),
        );
        chosen.device
    };

    let interfaces = {
        let usb_config = match device.active_configuration() {
            Ok(cfg) => cfg,
            Err(_) => {
                let cfg_val = device
                    .configurations()
                    .next()
                    .map(|c| c.configuration_value())
                    .context("USB device has no configuration descriptors")?;
                if let Err(err) = device.set_configuration(cfg_val).wait() {
                    tracing::debug!("USB set_configuration({cfg_val}) failed: {err}");
                }
                device
                    .active_configuration()
                    .ok()
                    .or_else(|| device.configurations().next())
                    .context("missing USB configuration descriptor")?
            }
        };
        usb_config
            .interface_alt_settings()
            .map(|alt| InterfaceCandidate {
                interface_number: alt.interface_number(),
                alternate_setting: alt.alternate_setting(),
                class_code: alt.class(),
                sub_class_code: alt.subclass(),
                protocol_code: alt.protocol(),
                bulk_endpoints: alt
                    .endpoints()
                    .filter(|ep| ep.transfer_type() == TransferType::Bulk)
                    .map(|ep| ep.address())
                    .collect(),
            })
            .collect::<Vec<_>>()
    };
    let selected = discovery::select_accessory_interface(&interfaces)?;

    let deadline = Instant::now() + config.claim_timeout;
    let interface = loop {
        ensure_not_cancelled(config)?;
        match device
            .detach_and_claim_interface(selected.interface_number)
            .wait()
        {
            Ok(iface) => break iface,
            Err(e) if e.kind() == ErrorKind::Busy && Instant::now() < deadline => {
                tracing::debug!(
                    "waiting for previous USB interface {} to close: {e}",
                    selected.interface_number
                );
                sleep_cancellable(config, Duration::from_millis(50))?;
            }
            Err(e) => return Err(e).context("claim USB accessory interface"),
        }
    };
    if selected.alternate_setting != 0 {
        interface
            .set_alt_setting(selected.alternate_setting)
            .wait()?;
    }
    let mut ep_in = interface
        .endpoint::<Bulk, In>(selected.input_endpoint)
        .context("open USB bulk IN endpoint")?;
    let ep_out = interface
        .endpoint::<Bulk, Out>(selected.output_endpoint)
        .context("open USB bulk OUT endpoint")?;
    if !needs_switch {
        // A prior host can exit mid-frame while an accessory or composite gadget stays up.
        let mut buf = ep_in.allocate(64 * 1024);
        let deadline = Instant::now() + config.drain_timeout;
        loop {
            ensure_not_cancelled(config)?;
            buf.clear();
            buf.set_requested_len(64 * 1024);
            let completion = ep_in.transfer_blocking(buf, Duration::from_millis(40));
            buf = completion.buffer;
            if completion.actual_len > 0 {
                tracing::debug!(
                    "discarded {} stale USB bytes before VERSION",
                    completion.actual_len
                );
            } else {
                match completion.status {
                    Ok(()) => {}
                    Err(TransferError::Cancelled) => {
                        tracing::trace!("USB input idle before VERSION");
                        break;
                    }
                    Err(e) => return Err(e).context("drain previous USB session"),
                }
            }
            ensure!(
                Instant::now() < deadline,
                "previous USB session still streaming"
            );
        }
    }
    emit_log(
        log,
        UsbLogLevel::Success,
        format!(
            "成功捕获 AOA 端点 (Bulk IN=0x{:02x}, Bulk OUT=0x{:02x})，启动协议握手状态机...",
            selected.input_endpoint, selected.output_endpoint
        ),
    );
    Ok(OpenedAccessory {
        device,
        interface,
        ep_in,
        ep_out,
        exit_on_close: config.exit_on_close,
        reset_on_close: config.reset_on_close || config.allow_aoa_switch,
    })
}

#[cfg(test)]
#[path = "../tests/unit/host_selection.rs"]
mod tests;
