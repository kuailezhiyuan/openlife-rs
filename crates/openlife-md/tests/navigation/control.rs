use super::*;

#[tokio::test]
async fn pre_ready_requests_never_enter_the_queue() {
    let (mut control, handle) = Control::new();
    let command = NavigationCommand::SetModule(NavigationStatus::Running);
    let mut reply = handle.try_submit(command.clone()).unwrap();
    assert_eq!(
        reply.try_recv().unwrap().unwrap(),
        NavigationResult::NotReady
    );
    assert_eq!(
        handle.execute(command).await.unwrap(),
        NavigationResult::NotReady
    );
    assert!(matches!(
        control.rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
fn repeated_start_advances_sequence_but_only_stop_invalidates_an_active_turn() {
    let (control, handle) = Control::new();
    control.ready();
    let before = *handle.state.borrow();
    assert_eq!(control.update(true).sequence, 1);
    let active = *handle.state.borrow();
    assert!(!control.accepts(before));
    assert_eq!(control.update(true).sequence, 2);
    assert!(control.accepts(active));
    assert_eq!(control.update(false).sequence, 3);
    assert!(!control.accepts(active));
    assert_eq!(control.update(false).sequence, 4);
    assert_eq!(control.update(true).sequence, 5);
    assert!(!control.accepts(active));
    assert_eq!(
        handle.subscription(),
        NavigationSubscription {
            sequence: 5,
            active: true
        }
    );
}

#[tokio::test]
async fn full_queue_waits_and_disconnect_releases_waiters_and_receipts() {
    let (control, handle) = Control::new();
    control.ready();
    control.update(true);
    let command = NavigationCommand::SetModule(NavigationStatus::Idle);
    let receipts: Vec<_> = (0..control.rx.max_capacity())
        .map(|_| handle.try_submit(command.clone()).unwrap())
        .collect();
    assert!(
        matches!(handle.try_submit(command.clone()), Err(TrySendError::Full(c)) if c == command)
    );
    let waiting = handle.execute(command.clone());
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    drop(control);
    assert_eq!(waiting.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    for receipt in receipts {
        assert!(receipt.await.is_err());
    }
    assert!(!handle.subscription().active);
    assert!(matches!(
        handle.try_submit(command),
        Err(TrySendError::Closed(_))
    ));
}
