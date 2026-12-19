use super::*;

#[test]
fn parse_outer_head_validates_channels_and_lengths() {
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::CMD, 8)).unwrap(),
        (frame::CMD, 8)
    );
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::VIDEO, 1024)).unwrap(),
        (frame::VIDEO, 1024)
    );
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::VEHICLE, 12)).unwrap(),
        (frame::VEHICLE, 12)
    );

    for bad_channel in [0, frame::VEHICLE + 1] {
        assert_eq!(
            frame::parse_outer_head(&frame::outer_head(bad_channel, 12))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
    // Shorter than the channel's inner header length.
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::CMD, 7))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::VIDEO, 11))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    // Larger than CMD's 40 KB cap or MAX_MESSAGE.
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(frame::CMD, 8 + 40 * 1024 + 1))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        frame::parse_outer_head(&frame::outer_head(
            frame::VIDEO,
            frame::MAX_MESSAGE as usize + 1
        ))
        .unwrap_err()
        .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn map_transfer_error_maps_cancellation_and_disconnect() {
    assert_eq!(
        map_transfer_error(TransferError::Cancelled).kind(),
        io::ErrorKind::TimedOut
    );
    assert_eq!(
        map_transfer_error(TransferError::Disconnected).kind(),
        io::ErrorKind::ConnectionAborted
    );
    assert_eq!(
        map_transfer_error(TransferError::Stall).kind(),
        io::ErrorKind::ConnectionReset
    );
}
