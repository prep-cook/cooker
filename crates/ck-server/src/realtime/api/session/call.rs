//! A relayed WebRTC call's `oai-events` data channel as a live session.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::Watch;
use ck_provider::codec::live::Refusal;
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::exec_session::{Frame, FrameSink, LiveUpstream};
use futures_util::StreamExt;
use tokio::sync::mpsc::{self, error::TrySendError};
use tokio_util::sync::CancellationToken;

use super::super::lifecycle::{ClientRead, ClientWrite};
use super::super::relay::{Events, MediaSession};
use super::{Opened, Stop, Transport, drive, error_event, settle_and_log};

/// Runs a relayed WebRTC call's `oai-events` data channel as a live session, then logs its end
/// and records its usage. Returns the end's cause, which closes the call and its media.
pub(in super::super) async fn run_call(
    opened: Opened,
    reserved: super::Reserved,
    events: Events,
    media: &dyn MediaSession,
) -> &'static str {
    let started = Instant::now();
    let Events {
        from_client,
        to_client,
        client_open,
        from_upstream,
        to_upstream,
    } = events;
    let stop = Arc::new(Mutex::new(None));
    let read = CallRx {
        rx: from_client,
        hangup: opened.hangup.clone(),
        key: opened.meter.watch(true),
        stop: stop.clone(),
    };
    let write = CallTx {
        tx: to_client,
        open: client_open,
        limit: opened.settings.write_timeout,
        stop: stop.clone(),
    };
    let frames = futures_util::stream::unfold(from_upstream, |mut rx| async move {
        rx.recv().await.map(|frame| (frame, rx))
    });
    let upstream = LiveUpstream {
        sink: UpstreamTx(to_upstream),
        frames: frames.boxed(),
    };
    let (session_id, ended, held) = drive(&opened, reserved, upstream, read, write).await;
    let stop = *stop.lock().unwrap_or_else(PoisonError::into_inner);
    let transport = Transport::Call(media.rtp());
    settle_and_log(opened, started, &session_id, ended, held, stop, transport).await
}

type Stopped = Arc<Mutex<Option<Stop>>>;

fn stopped(slot: &Stopped, stop: Stop) {
    slot.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(stop);
}

/// The client side of a call: its data channel's messages until a hangup or its key's end.
struct CallRx {
    rx: mpsc::Receiver<Frame>,
    hangup: CancellationToken,
    key: Watch,
    stop: Stopped,
}

impl ClientRead for CallRx {
    async fn recv(&mut self) -> Option<Frame> {
        tokio::select! {
            biased;
            () = self.hangup.cancelled() => {
                stopped(&self.stop, Stop::Hangup);
                None
            }
            update = self.key.next() => {
                if update.is_none() {
                    stopped(&self.stop, Stop::KeyEnded);
                }
                update
            }
            frame = self.rx.recv() => frame,
        }
    }
}

/// The queue to the client's data channel. The upstream's messages carry the usage and are read
/// one after the other, so a client that takes none must not hold them up.
struct CallTx {
    tx: mpsc::Sender<Frame>,
    /// Whether the client opened the channel, which starts to empty the queue.
    open: Arc<AtomicBool>,
    limit: Duration,
    stop: Stopped,
}

impl ClientWrite for CallTx {
    /// Without a channel, what the queue has no room for is dropped: a call may use audio alone.
    /// A client that stopped reading its channel ends the session, as one behind a socket does.
    async fn send(&mut self, frame: Frame) -> Result<(), ()> {
        if !self.open.load(Ordering::Acquire) {
            return match self.tx.try_send(frame) {
                Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
                Err(TrySendError::Closed(_)) => Err(()),
            };
        }
        let started = Instant::now();
        match tokio::time::timeout(self.limit, self.tx.send(frame)).await {
            Ok(sent) => sent.map_err(drop),
            Err(_) => {
                let blocked = started.elapsed();
                stopped(&self.stop, Stop::WriteTimeout { blocked });
                Err(())
            }
        }
    }

    async fn refuse(&mut self, refusal: Refusal) -> Result<(), ()> {
        self.send(Frame::Text(
            error_event(refusal.code, refusal.message, refusal.param).into(),
        ))
        .await
    }
}

/// The queue to the upstream's data channel.
struct UpstreamTx(mpsc::Sender<Frame>);

impl FrameSink for UpstreamTx {
    async fn send(&mut self, frame: Frame) -> Result<(), ExecError> {
        self.0
            .send(frame)
            .await
            .map_err(|_| ExecError::local(502, FailureScope::Transport, "WebRTC data channel closed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_client_that_takes_no_messages_never_holds_up_the_session() {
        let (tx, mut rx) = mpsc::channel(1);
        let open = Arc::new(AtomicBool::new(false));
        let stop = Stopped::default();
        let mut client = CallTx {
            tx,
            open: open.clone(),
            limit: Duration::from_millis(20),
            stop: stop.clone(),
        };
        let frame = |text: &'static str| Frame::Text(text.into());
        assert_eq!(client.send(frame("kept")).await, Ok(()));
        assert_eq!(client.send(frame("dropped")).await, Ok(()), "no channel yet");
        assert!(stop.lock().unwrap().is_none());
        open.store(true, Ordering::Release);
        assert_eq!(
            client.send(frame("late")).await,
            Err(()),
            "an open channel nobody reads"
        );
        assert!(matches!(*stop.lock().unwrap(), Some(Stop::WriteTimeout { .. })));
        assert_eq!(rx.recv().await, Some(frame("kept")));
        assert_eq!(client.send(frame("read again")).await, Ok(()));
        drop(rx);
        open.store(false, Ordering::Release);
        assert_eq!(client.send(frame("gone")).await, Err(()));
    }
}
