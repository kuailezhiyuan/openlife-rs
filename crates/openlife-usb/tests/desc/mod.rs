use super::*;

fn setup(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> Vec<u8> {
    let mut raw = vec![request_type, request];
    raw.extend_from_slice(&value.to_le_bytes());
    raw.extend_from_slice(&index.to_le_bytes());
    raw.extend_from_slice(&length.to_le_bytes());
    raw
}

#[test]
fn the_descriptors_are_the_shape_a_head_unit_looks_for() {
    let blob = descriptors();

    assert_eq!(&blob[0..4], &3u32.to_le_bytes(), "header magic, version 2");
    assert_eq!(
        u32::from_le_bytes(blob[4..8].try_into().unwrap()) as usize,
        blob.len(),
        "the length the header carries is the length of the blob"
    );
    assert_eq!(
        &blob[8..12],
        &(1u32 | 2 | 64).to_le_bytes(),
        "full speed, high speed, and every control recipient"
    );
    assert_eq!(&blob[12..16], &3u32.to_le_bytes(), "descriptors per speed");
    assert_eq!(
        &blob[16..20],
        &3u32.to_le_bytes(),
        "and again for the other"
    );

    // Both speeds describe the same interface, so the second copy starts
    // three descriptors after the first.
    let first = &blob[20..43];
    let second = &blob[43..66];
    assert_eq!(first[0] as usize, 9, "interface descriptor length");
    assert_eq!(first[1], 4, "and its type");
    assert_eq!(first[4], 2, "two endpoints");
    assert_eq!(&first[5..8], &[0xff, 0xff, 0x00], "the accessory's class");
    assert_eq!(first[8], 0, "no interface string");

    // The endpoint a head unit reads by position is the first one, and it is
    // the one the device sends on.
    assert_eq!(first[9], 7, "endpoint descriptor length");
    assert_eq!(first[10], 5, "and its type");
    assert_eq!(first[11], 0x81, "in first");
    assert_eq!(first[12], 2, "bulk");
    assert_eq!([first[13], first[14]], [64, 0], "full-speed packet size");
    assert_eq!(first[18], 0x02, "then out");
    assert_eq!([first[20], first[21]], [64, 0], "and the same size");

    assert_eq!(second[11], 0x81, "the high-speed copy is in, then out");
    assert_eq!([second[13], second[14]], [0, 2], "512-byte packets");
    assert_eq!(second[18], 0x02);
    assert_eq!([second[20], second[21]], [0, 2]);
}

#[test]
fn the_strings_blob_says_it_has_no_strings_and_not_that_it_is_empty() {
    let blob = strings();

    assert_eq!(&blob[0..4], &2u32.to_le_bytes(), "its own magic");
    assert_eq!(&blob[4..8], &16u32.to_le_bytes(), "its own length");
    assert_eq!(&blob[8..16], &[0u8; 8], "no strings and no languages");
}

#[test]
fn the_three_requests_are_recognised_and_nothing_else_is() {
    let cases = [
        (setup(0xc0, 51, 0, 0, 2), Accessory::GetProtocol),
        (setup(0x40, 52, 0, 1, 5), Accessory::Identify { index: 1 }),
        (setup(0x40, 53, 0, 0, 0), Accessory::Start),
    ];
    for (raw, expected) in cases {
        let parsed = Setup::decode(&raw).expect("eight bytes is a setup packet");
        assert_eq!(parsed.accessory(), Some(expected), "{raw:02x?}");
    }

    // The requests that come with them, and which are not this device's to
    // answer: one the protocol defines and CarLife never sends, two standard
    // ones the kernel handles itself, and one that is not one of the three.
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
