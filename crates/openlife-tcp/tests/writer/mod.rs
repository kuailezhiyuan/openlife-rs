use super::*;
use frame::CMD;
use openlife_proto::service::MIC_RECOG_START;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn confirmation_waits_for_the_last_byte_and_reports_a_partial_write_failure() {
    for disconnect in [false, true] {
        let (queue, pending) = mpsc::channel(2);
        let mut tx = TcpSender {
            outgoing: vec![queue],
        };
        let frame = Chunk {
            channel: CMD,
            body: frame::encode(CMD, MIC_RECOG_START, 0, &[]),
        };
        // No worker yet. Ordinary admission can finish immediately.
        tx.send(frame.clone()).await.unwrap();
        let (writer, mut peer) = tokio::io::duplex(1);
        let command = frame.clone();
        let confirmed = async move { tx.send_confirmed(command).await };
        tokio::pin!(confirmed);
        let worker = tokio::spawn(write_frames(writer, CMD, pending));
        let mut seen = vec![0; frame.body.len() + 1];
        tokio::select! {
            biased;
            result = &mut confirmed => panic!("premature receipt: {result:?}"),
            result = peer.read_exact(&mut seen) => result.unwrap(),
        };
        assert_eq!(seen[..frame.body.len()], frame.body);
        assert_eq!(seen[frame.body.len()], frame.body[0]);
        if disconnect {
            drop(peer);
            let error = confirmed.await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(
                error.to_string(),
                worker.await.unwrap().unwrap_err().to_string()
            );
        } else {
            let mut rest = vec![0; frame.body.len() - 1];
            peer.read_exact(&mut rest).await.unwrap();
            assert_eq!(rest, frame.body[1..]);
            confirmed.await.unwrap();
            worker.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn a_partial_vr_write_releases_the_sender_without_cancelling_the_frame() {
    use frame::VR;
    use openlife_proto::service::VR_DATA;
    timeout(Duration::from_secs(2), async {
        let (cmd, cmd_rx) = mpsc::channel(1);
        let (vr, vr_rx) = mpsc::channel(1);
        let mut outgoing = vec![cmd; VR as usize - 1];
        outgoing.push(vr);
        let mut tx = TcpSender { outgoing };
        let (cmd_writer, mut cmd_peer) = tokio::io::duplex(128);
        let (vr_writer, mut vr_peer) = tokio::io::duplex(1);
        let cmd_worker = tokio::spawn(write_frames(cmd_writer, CMD, cmd_rx));
        let vr_worker = tokio::spawn(write_frames(vr_writer, VR, vr_rx));

        let pcm = Chunk {
            channel: VR,
            body: frame::encode(VR, VR_DATA, 0, &[1, 2]),
        };
        let mut done = tx
            .start_confirmed(pcm.clone())
            .await
            .unwrap()
            .into_pending()
            .unwrap();
        let mut bytes = vec![0; pcm.body.len()];
        vr_peer.read_exact(&mut bytes[..1]).await.unwrap();
        let control = Chunk {
            channel: CMD,
            body: frame::encode(CMD, MIC_RECOG_START, 0, &[]),
        };
        tokio::select! {
            biased;
            result = &mut done => panic!("premature VR receipt: {result:?}"),
            result = tx.send_confirmed(control.clone()) => result.unwrap(),
        }
        assert_eq!(
            frame::read_inner(&mut cmd_peer, CMD)
                .await
                .unwrap()
                .unwrap()
                .body,
            control.body
        );
        drop(done);
        vr_peer.read_exact(&mut bytes[1..]).await.unwrap();
        assert_eq!(bytes, pcm.body);
        drop(tx);
        cmd_worker.await.unwrap().unwrap();
        vr_worker.await.unwrap().unwrap();
    })
    .await
    .expect("CMD progresses while the VR socket is stalled");
}
