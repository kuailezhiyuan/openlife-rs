use super::*;
use futures_util::FutureExt;

#[tokio::test]
async fn pre_ready_requests_never_enter_the_queue() {
    let (mut control, handle) = Control::new();
    let command = NavigationCommand::SetModule(NavigationStatus::Running);
    let mut reply = handle.try_submit(command.clone()).unwrap();
    assert_eq!(
        reply.try_recv().unwrap().unwrap(),
        NavigationResult::NotReady
    );
    let permit = handle.reserve().await.unwrap();
    let mut receipt = permit.send(command.clone()).unwrap();
    assert_eq!(
        receipt.try_recv().unwrap().unwrap(),
        NavigationResult::NotReady
    );
    assert_eq!(control.rx.capacity(), control.rx.max_capacity());
    assert_eq!(
        handle.execute(command).await.unwrap(),
        NavigationResult::NotReady
    );
    assert!(matches!(
        control.rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn cancelling_a_wait_and_dropping_a_permit_leave_capacity_for_other_senders() {
    let (mut control, handle) = Control::new();
    control.ready();
    let command = NavigationCommand::SetModule(NavigationStatus::Idle);
    let capacity = control.rx.max_capacity();
    for _ in 0..capacity {
        handle.try_submit(command.clone()).unwrap();
    }
    assert!(handle.reserve().now_or_never().is_none());
    let waiting = handle.reserve();
    tokio::pin!(waiting);
    assert!(futures_util::poll!(&mut waiting).is_pending());
    control.rx.try_recv().unwrap();
    let permit = waiting.now_or_never().unwrap().unwrap();
    assert!(matches!(
        handle.try_submit(command.clone()),
        Err(TrySendError::Full(_))
    ));
    drop(permit);
    assert_eq!(control.rx.len(), capacity - 1);
    handle.try_submit(command).unwrap();
}

#[tokio::test]
async fn reserved_turn_uses_state_and_fifo_order_at_submission() {
    let (mut control, handle) = Control::new();
    let permit: crate::NavigationPermit<'_> = handle.reserve().await.unwrap();
    control.ready();
    control.update(true);
    control.update(false);
    let current = control.update(true);
    let module = NavigationCommand::SetModule(NavigationStatus::Running);
    handle.try_submit(module.clone()).unwrap();
    let turn = NavigationCommand::SendTurn(NextTurn {
        action: 1,
        next_turn: 7,
        road_name: "Lake Road".into(),
        total_distance: 500,
        remaining_distance: 100,
        detail: crate::TurnDetail::TimeSeconds(12),
    });
    drop(permit.send(turn.clone()).unwrap());
    assert_eq!(control.rx.try_recv().unwrap().into_command(), module);
    let Request::Ordinary { command, state, .. } = control.rx.try_recv().unwrap() else {
        panic!("expected a turn");
    };
    assert_eq!(command, turn);
    assert_eq!(state.subscription, current);
    assert!(control.accepts(state));
    control.update(false);
    control.update(true);
    assert!(!control.accepts(state));
}

#[tokio::test]
async fn disconnect_invalidates_an_unused_permit_even_before_ready() {
    let (mut control, handle) = Control::new();
    let permit = handle.reserve().await.unwrap();
    control.close();
    let command = NavigationCommand::SetModule(NavigationStatus::Idle);
    assert_eq!(
        permit.send(command).unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        handle.reserve().await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(control.rx.is_empty());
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
    let reserving = handle.reserve();
    tokio::pin!(reserving);
    assert!(futures_util::poll!(&mut reserving).is_pending());
    drop(control);
    assert_eq!(
        reserving.await.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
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
