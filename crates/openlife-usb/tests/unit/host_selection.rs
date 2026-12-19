use super::discovery::{
    match_reenumerated_accessory, pair, select_accessory_interface, select_device, DeviceMatch,
    InterfaceCandidate, SelectedInterface, UsbDeviceCandidate, UsbFilter,
};
use super::reconnect::{connect_with_retry, ReconnectPolicy};
use crate::aoa::{is_candidate, request_accessory_with, AoaControl, AoaIdentity};
use anyhow::{bail, Result};
use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn dev(vid: u16, pid: u16, device_class: u8, serial: Option<&str>) -> UsbDeviceCandidate {
    UsbDeviceCandidate {
        vid,
        pid,
        device_class,
        bus: 1,
        address: 2,
        serial: serial.map(str::to_owned),
        interface_classes: Vec::new(),
        aoa_supported: None,
    }
}

fn dev_with_aoa(
    vid: u16,
    pid: u16,
    serial: Option<&str>,
    aoa_supported: Option<bool>,
) -> UsbDeviceCandidate {
    UsbDeviceCandidate {
        aoa_supported,
        ..dev(vid, pid, 0x00, serial)
    }
}

fn dev_with_classes(
    vid: u16,
    pid: u16,
    device_class: u8,
    serial: Option<&str>,
    interface_classes: &[u8],
) -> UsbDeviceCandidate {
    UsbDeviceCandidate {
        interface_classes: interface_classes.to_vec(),
        ..dev(vid, pid, device_class, serial)
    }
}

#[test]
fn candidate_allows_generic_android_phones_and_excludes_hubs() {
    for pid in 0x2d00..=0x2d05 {
        assert!(is_candidate(0x18d1, pid, 0x00, false));
    }
    assert!(!is_candidate(0x1d6b, 0x0104, 0x00, false));
    assert!(is_candidate(0x1d6b, 0x0104, 0x00, true));
    assert!(is_candidate(0x18d1, 0x4ee7, 0x00, true));
    assert!(is_candidate(0x2717, 0xff48, 0x00, true));
    assert!(!is_candidate(0x2109, 0x2817, 0x09, true));

    let mixed = vec![
        dev_with_aoa(0x05ac, 0x12a8, Some("IPHONE"), Some(false)),
        dev_with_aoa(0x2717, 0xff48, Some("XIAOMI"), Some(true)),
    ];
    assert_eq!(
        select_device(
            &mixed,
            &UsbFilter {
                serial: None,
                allow_aoa_switch: true,
            },
        )
        .unwrap(),
        DeviceMatch {
            index: 1,
            needs_aoa_switch: true,
        }
    );
}

#[test]
fn use_direction_and_reject_ambiguous_endpoints() {
    assert_eq!(pair([3, 0x82].into_iter()).unwrap(), (0x82, 3));
    assert!(pair([0x81].into_iter()).is_err());
    assert!(pair([0x81, 2, 0x83].into_iter()).is_err());
}

#[test]
fn select_device_handles_multi_device_and_serial_disambiguation() {
    let devices = vec![
        dev(0x2717, 0xff48, 0x00, Some("XIAOMI-1")),
        dev(0x18d1, 0x4ee7, 0x00, Some("PIXEL-2")),
    ];
    let err = select_device(
        &devices,
        &UsbFilter {
            serial: None,
            allow_aoa_switch: true,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("2717:ff48 (serial=XIAOMI-1)"));
    assert!(err.contains("18d1:4ee7 (serial=PIXEL-2)"));

    let with_peripherals = vec![
        dev_with_classes(0x24ae, 0x2013, 0x00, None, &[0x03]), // HID mouse/keyboard
        dev_with_classes(0x041e, 0x327c, 0xef, None, &[0x01, 0x03]), // USB audio speaker + HID
        dev_with_classes(0x1d6b, 0x0104, 0xef, Some("LynxAir-1"), &[0xff]), // CarLife box
    ];
    assert_eq!(
        select_device(
            &with_peripherals,
            &UsbFilter {
                serial: None,
                allow_aoa_switch: true,
            },
        )
        .unwrap(),
        DeviceMatch {
            index: 2,
            needs_aoa_switch: true,
        }
    );

    assert_eq!(
        select_device(
            &devices,
            &UsbFilter {
                serial: Some("XIAOMI-1".into()),
                allow_aoa_switch: true,
            }
        )
        .unwrap(),
        DeviceMatch {
            index: 0,
            needs_aoa_switch: true,
        }
    );

    let with_accessory = vec![
        dev(0x2717, 0xff48, 0x00, Some("XIAOMI-1")),
        dev(0x18d1, 0x2d01, 0x00, Some("PIXEL-2")),
    ];
    assert_eq!(
        select_device(
            &with_accessory,
            &UsbFilter {
                serial: None,
                allow_aoa_switch: true,
            }
        )
        .unwrap(),
        DeviceMatch {
            index: 1,
            needs_aoa_switch: false,
        }
    );
}

#[test]
fn match_reenumerated_accessory_handles_serial_and_fallback() {
    let exact = vec![
        dev(0x2717, 0xff48, 0x00, Some("OTHER")),
        dev(0x18d1, 0x2d01, 0x00, Some("PHONE-A")),
    ];
    assert_eq!(
        match_reenumerated_accessory(&exact, Some("PHONE-A"), false).unwrap(),
        Some(1)
    );

    let changed_serial = vec![dev(0x18d1, 0x2d00, 0x00, Some("AOA-NEW"))];
    assert_eq!(
        match_reenumerated_accessory(&changed_serial, Some("PHONE-A"), false).unwrap(),
        None
    );
    assert_eq!(
        match_reenumerated_accessory(&changed_serial, Some("PHONE-A"), true).unwrap(),
        Some(0)
    );

    let two_accessories = vec![
        dev(0x18d1, 0x2d00, 0x00, Some("AOA-1")),
        dev(0x18d1, 0x2d01, 0x00, Some("AOA-2")),
    ];
    assert_eq!(
        match_reenumerated_accessory(&two_accessories, Some("PHONE-A"), true).unwrap(),
        None
    );
    assert!(match_reenumerated_accessory(&two_accessories, None, false).is_err());
}

#[test]
fn select_accessory_interface_picks_ff_ff_00_on_composite_device() {
    let interfaces = vec![
        InterfaceCandidate {
            interface_number: 0,
            alternate_setting: 0,
            class_code: 0xff,
            sub_class_code: 0xff,
            protocol_code: 0x00,
            bulk_endpoints: vec![0x81, 0x02],
        },
        InterfaceCandidate {
            interface_number: 1,
            alternate_setting: 0,
            class_code: 0xff,
            sub_class_code: 0x42,
            protocol_code: 0x01,
            bulk_endpoints: vec![0x83, 0x04],
        },
    ];
    assert_eq!(
        select_accessory_interface(&interfaces).unwrap(),
        SelectedInterface {
            interface_number: 0,
            alternate_setting: 0,
            input_endpoint: 0x81,
            output_endpoint: 0x02,
        }
    );
    assert!(select_accessory_interface(&interfaces[1..]).is_err());
}

struct MockAoa {
    protocol: u16,
    sent: RefCell<Vec<(u16, String)>>,
    started: RefCell<bool>,
}

impl AoaControl for MockAoa {
    fn get_protocol(&self) -> Result<u16> {
        Ok(self.protocol)
    }

    fn send_string(&self, index: u16, value: &str) -> Result<()> {
        self.sent.borrow_mut().push((index, value.to_owned()));
        Ok(())
    }

    fn start_accessory(&self) -> Result<()> {
        *self.started.borrow_mut() = true;
        Ok(())
    }
}

#[test]
fn aoa_request_sends_six_identity_strings_and_rejects_version_zero() {
    let bad = MockAoa {
        protocol: 0,
        sent: RefCell::new(Vec::new()),
        started: RefCell::new(false),
    };
    assert!(request_accessory_with(&bad, &AoaIdentity::default()).is_err());
    assert!(bad.sent.borrow().is_empty());
    assert!(!*bad.started.borrow());

    let ok = MockAoa {
        protocol: 2,
        sent: RefCell::new(Vec::new()),
        started: RefCell::new(false),
    };
    assert_eq!(
        request_accessory_with(&ok, &AoaIdentity::default()).unwrap(),
        2
    );
    assert_eq!(ok.sent.borrow().len(), 6);
    assert_eq!(ok.sent.borrow()[1], (1, "CarLife".to_owned()));
    assert!(*ok.started.borrow());

    let def = AoaIdentity::default();
    assert_eq!(def.manufacturer, "Baidu");
    assert_eq!(def.model, "CarLife");
    assert_eq!(def.version, "1.0.0");
}

#[tokio::test]
async fn connect_with_retry_recovers_and_stops_at_max_attempts() {
    let policy = ReconnectPolicy {
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(4),
        max_attempts: Some(3),
    };
    assert_eq!(
        policy.next_backoff(Duration::from_millis(3)),
        Duration::from_millis(4)
    );

    let attempts = AtomicUsize::new(0);
    let value = connect_with_retry(&policy, || {
        let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            if n < 3 {
                bail!("waiting for phone");
            }
            Ok(42)
        }
    })
    .await
    .unwrap();
    assert_eq!(value, 42);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let fail_attempts = AtomicUsize::new(0);
    let err = connect_with_retry(&policy, || {
        fail_attempts.fetch_add(1, Ordering::SeqCst);
        async { Result::<()>::Err(anyhow::anyhow!("no device")) }
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no device"));
    assert_eq!(fail_attempts.load(Ordering::SeqCst), 3);
}

#[test]
fn peripheral_filter_allows_composite_vendor_devices_and_respects_no_switch() {
    use super::discovery::is_peripheral_interface_classes;

    assert!(is_peripheral_interface_classes(&[0x03]));
    assert!(is_peripheral_interface_classes(&[0x01, 0x03, 0x08]));
    assert!(!is_peripheral_interface_classes(&[]));
    // Composite Android/box devices mixing HID/ADB/vendor (`0xff`) are NOT skipped.
    assert!(!is_peripheral_interface_classes(&[0x03, 0xff]));

    let mixed = vec![
        dev_with_classes(0x1d6b, 0x0104, 0xef, Some("COMPOSITE"), &[0x03, 0xff]),
        dev(0x18d1, 0x2d00, 0x00, Some("AOA")),
    ];
    assert_eq!(
        select_device(
            &mixed[..1],
            &UsbFilter {
                serial: None,
                allow_aoa_switch: true,
            },
        )
        .unwrap(),
        DeviceMatch {
            index: 0,
            needs_aoa_switch: true,
        }
    );
    assert!(select_device(
        &mixed[..1],
        &UsbFilter {
            serial: None,
            allow_aoa_switch: false,
        },
    )
    .is_err());
    assert_eq!(
        select_device(
            &mixed,
            &UsbFilter {
                serial: None,
                allow_aoa_switch: false,
            },
        )
        .unwrap(),
        DeviceMatch {
            index: 1,
            needs_aoa_switch: false,
        }
    );
}

#[test]
fn backoff_saturates_and_cancellation_stops_open() {
    use super::open::ensure_not_cancelled;
    use super::UsbConfig;
    use std::sync::{atomic::AtomicBool, Arc};

    let policy = ReconnectPolicy {
        initial_backoff: Duration::from_secs(1),
        max_backoff: Duration::from_secs(3),
        max_attempts: None,
    };
    assert_eq!(
        policy.next_backoff(Duration::MAX),
        Duration::from_secs(3),
        "saturating_mul prevents Duration overflow"
    );

    let flag = Arc::new(AtomicBool::new(false));
    let config = UsbConfig {
        cancel: Some(flag.clone()),
        ..Default::default()
    };
    ensure_not_cancelled(&config).unwrap();
    flag.store(true, Ordering::Release);
    assert!(ensure_not_cancelled(&config).is_err());
}
