use super::*;

fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Vec<u8> {
    let mut raw = vec![request_type, request];
    raw.extend_from_slice(&value.to_le_bytes());
    raw.extend_from_slice(&index.to_le_bytes());
    raw.extend_from_slice(&length.to_le_bytes());
    raw
}

#[test]
fn the_three_requests_are_recognised_and_nothing_else_is() {
    let cases = [
        (setup(0xc0, 51, 0, 0, 2), AccessoryRequest::GetProtocol),
        (
            setup(0x40, 52, 0, 1, 5),
            AccessoryRequest::Identify { index: 1 },
        ),
        (setup(0x40, 53, 0, 0, 0), AccessoryRequest::Start),
    ];
    for (raw, expected) in cases {
        let parsed = Setup::decode(&raw).expect("eight bytes is a setup packet");
        assert_eq!(parsed.accessory(), Some(expected), "{raw:02x?}");
    }

    for raw in [
        setup(0x40, 58, 0, 0, 0),
        setup(0x80, 51, 0, 0, 2),
        setup(0x01, 52, 0, 1, 5),
        setup(0xc0, 50, 0, 0, 2),
    ] {
        let parsed = Setup::decode(&raw).expect("eight bytes is a setup packet");
        assert_eq!(parsed.accessory(), None, "{raw:02x?}");
    }
}

#[test]
fn a_request_is_unpacked_field_by_field() {
    let raw = setup(0x40, 53, 0x1234, 0x5678, 0xfffe);
    let parsed = Setup::decode(&raw).expect("eight bytes is a setup packet");

    assert_eq!(parsed.request_type, 0x40);
    assert_eq!(parsed.request, 53);
    assert_eq!(parsed.value, 0x1234);
    assert_eq!(parsed.index, 0x5678);
    assert_eq!(parsed.length, 0xfffe);
    assert_eq!(parsed.direction(), "out");

    let inbound = Setup::decode(&setup(0xc0, 51, 0, 0, 2)).expect("eight bytes");
    assert_eq!(inbound.direction(), "in");
}

#[test]
fn a_short_read_is_not_a_request() {
    assert_eq!(Setup::decode(&[0xc0, 51, 0, 0, 0, 0, 0]), None);
    assert_eq!(Setup::decode(&[]), None);
}

#[test]
fn the_version_answer_is_two_little_endian_bytes() {
    assert_eq!(version_reply(), [2, 0], "version 2, low byte first");
}

#[test]
fn the_device_is_an_accessory_before_anyone_asks() {
    let identity = Identity::accessory("nanopi-duo2", "friendlyarm");

    assert_eq!(
        (identity.vid, identity.pid),
        (0x18d1, 0x2d00),
        "the numbers a head unit checks before it talks CarLife"
    );
    assert_eq!(
        identity.manufacturer, "friendlyarm",
        "the maker is the caller's, since hosts read that string"
    );
    assert_eq!(
        identity.product, "nanopi-duo2",
        "and the name it enumerates under"
    );
    assert_eq!(identity.serial, "nanopi-duo2", "and the serial");
}
