//! The queue that carries what other threads send on dynamic channels (microphone packets, camera
//! samples) to the session loop, which encodes and writes it.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::sync::LockExt;

use ironrdp::pdu::{PduResult, pdu_other_err};
use ironrdp::svc::SvcMessage;
use ironrdp_rdpeai::client::{AudioPacketSink, DvcUplink};
use ironrdp_rdpecam::SampleUplink;
use tokio::sync::Notify;

/// How many camera samples may wait to be written. The server asks for each sample, so more only
/// pile up when the network is slow; a sample that doesn't fit is refused and the server's request
/// stays outstanding.
const MAX_QUEUED_SAMPLES: usize = 3;

/// How many microphone packets may wait to be written: about 2 s at the usual 20 ms a packet. When
/// the network stalls longer than that the oldest packets are dropped, so audio doesn't fall ever
/// further behind and memory stays bounded.
const MAX_QUEUED_AUDIO: usize = 100;

thread_local! {
    /// Set while an audio packet sink is running on this thread. `RdpeaiClient` sends packets and
    /// replies through the same uplink function; the packet sink calls it synchronously, so this
    /// tells the two apart by who is calling, not by what is sent.
    static SENDING_AUDIO: Cell<bool> = const { Cell::new(false) };
}

/// Runs `send` with the uplink calls it makes counted as audio packets.
fn as_audio<R>(send: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SENDING_AUDIO.with(|flag| flag.set(self.0));
        }
    }
    let _restore = Restore(SENDING_AUDIO.with(|flag| flag.replace(true)));
    send()
}

/// Marks what `sink` sends through [`Uplink::audio`] as audio packets, which are dropped when the
/// connection stalls. Everything else sent through it is a reply and is never dropped.
pub(super) fn audio_packets(mut sink: AudioPacketSink) -> AudioPacketSink {
    Box::new(move |packet| as_audio(|| sink(packet)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A camera sample, counted against [`MAX_QUEUED_SAMPLES`].
    Sample,
    /// A microphone packet, counted against [`MAX_QUEUED_AUDIO`].
    Audio,
    /// Anything that must not be lost, such as the replies that share the microphone's queue.
    Other,
}

struct Queued {
    channel_id: u32,
    messages: Vec<SvcMessage>,
    kind: Kind,
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Queued>,
    samples: usize,
    audio: usize,
    /// Audio is being dropped; set until the queue has drained, so a stall is logged once.
    stalled: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Notify,
}

impl Shared {
    fn push(&self, channel_id: u32, messages: Vec<SvcMessage>, kind: Kind) -> Result<(), Refused> {
        let mut queue = self.queue.locked();
        if queue.closed {
            return Err(Refused::Stopped);
        }
        match kind {
            Kind::Sample if queue.samples >= MAX_QUEUED_SAMPLES => return Err(Refused::Full),
            Kind::Sample => queue.samples += 1,
            Kind::Audio => {
                if queue.audio >= MAX_QUEUED_AUDIO {
                    let oldest = queue.entries.iter().position(|e| e.kind == Kind::Audio);
                    if let Some(oldest) = oldest {
                        queue.entries.remove(oldest);
                        queue.audio -= 1;
                    }
                    if !queue.stalled {
                        queue.stalled = true;
                        tracing::warn!(
                            "the connection can't keep up with the microphone; dropping its oldest audio"
                        );
                    }
                }
                queue.audio += 1;
            }
            Kind::Other => {}
        }
        queue.entries.push_back(Queued {
            channel_id,
            messages,
            kind,
        });
        drop(queue);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<(u32, Vec<SvcMessage>)> {
        let mut queue = self.queue.locked();
        let queued = queue.entries.pop_front()?;
        match queued.kind {
            Kind::Sample => queue.samples -= 1,
            Kind::Audio => {
                queue.audio -= 1;
                if queue.audio == 0 {
                    queue.stalled = false;
                }
            }
            Kind::Other => {}
        }
        Some((queued.channel_id, queued.messages))
    }
}

/// Why a message was not queued.
enum Refused {
    /// Too many camera samples are waiting.
    Full,
    /// The session loop is gone.
    Stopped,
}

/// The sending side, for one connection. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub(in crate::session) struct Uplink {
    shared: Arc<Shared>,
}

/// The receiving side, owned by the session loop.
pub(in crate::session) struct UplinkReceiver {
    shared: Arc<Shared>,
}

impl Uplink {
    pub(in crate::session) fn new() -> (Self, UplinkReceiver) {
        let shared = Arc::new(Shared::default());
        (
            Self {
                shared: Arc::clone(&shared),
            },
            UplinkReceiver { shared },
        )
    }

    /// For [`ironrdp_rdpeai::client::RdpeaiClient`]. Never refuses while the session runs: the
    /// replies that share the queue must not be lost. Past [`MAX_QUEUED_AUDIO`] waiting packets the
    /// oldest packet goes instead. What is sent from inside an [`audio_packets`] sink is a packet;
    /// anything else (Formats, Open and Format Change replies, which can also be two messages) is
    /// a reply, which is never dropped.
    pub(super) fn audio(&self) -> DvcUplink {
        let this = self.clone();
        Box::new(move |channel_id, messages| {
            let kind = if SENDING_AUDIO.with(Cell::get) {
                Kind::Audio
            } else {
                Kind::Other
            };
            this.shared
                .push(channel_id, messages, kind)
                .map_err(|_| pdu_other_err!("the session loop stopped"))
        })
    }

    /// For the camera device channels. Refuses a sample while [`MAX_QUEUED_SAMPLES`] wait.
    pub(super) fn samples(&self) -> SampleUplink {
        let this = self.clone();
        Arc::new(move |channel_id, messages| -> PduResult<()> {
            this.shared
                .push(channel_id, messages, Kind::Sample)
                .map_err(|refused| match refused {
                    Refused::Full => pdu_other_err!("the camera sample queue is full"),
                    Refused::Stopped => pdu_other_err!("the session loop stopped"),
                })
        })
    }
}

impl UplinkReceiver {
    /// The next queued messages and the dynamic channel they are for, in the order they were
    /// queued. Waits while there are none.
    pub(in crate::session) async fn recv(&mut self) -> (u32, Vec<SvcMessage>) {
        loop {
            // Asked for before looking, so a push in between is not missed.
            let notified = self.shared.ready.notified();
            if let Some(queued) = self.shared.pop() {
                return queued;
            }
            notified.await;
        }
    }
}

impl Drop for UplinkReceiver {
    fn drop(&mut self) {
        let mut queue = self.shared.queue.locked();
        queue.closed = true;
        queue.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message whose size says which one it is.
    fn marked(size: usize) -> Vec<SvcMessage> {
        vec![SvcMessage::from(vec![0u8; size])]
    }

    fn sizes((_, messages): &(u32, Vec<SvcMessage>)) -> Vec<usize> {
        messages.iter().map(SvcMessage::unframed_pdu_size).collect()
    }

    #[tokio::test]
    async fn samples_are_limited_until_taken() {
        let (uplink, mut receiver) = Uplink::new();
        let samples = uplink.samples();
        for _ in 0..MAX_QUEUED_SAMPLES {
            samples(1, Vec::new()).unwrap();
        }
        assert!(samples(1, Vec::new()).is_err(), "the queue is full");
        receiver.recv().await;
        samples(1, Vec::new()).unwrap();
    }

    #[tokio::test]
    async fn messages_arrive_with_their_channel() {
        let (uplink, mut receiver) = Uplink::new();
        let (mut audio, samples) = (uplink.audio(), uplink.samples());
        audio(3, marked(1)).unwrap();
        samples(7, marked(2)).unwrap();
        assert_eq!(receiver.recv().await.0, 3);
        assert_eq!(receiver.recv().await.0, 7);
    }

    #[tokio::test]
    async fn audio_is_never_refused_and_arrives_in_order() {
        let (uplink, mut receiver) = Uplink::new();
        let mut audio = uplink.audio();
        for n in 1..=10 {
            as_audio(|| audio(1, marked(n))).unwrap();
        }
        for n in 1..=10 {
            assert_eq!(sizes(&receiver.recv().await), [n]);
        }
    }

    #[tokio::test]
    async fn the_oldest_audio_goes_first_and_replies_stay() {
        let (uplink, mut receiver) = Uplink::new();
        let mut audio = uplink.audio();
        let packet = |n: usize| {
            vec![
                SvcMessage::from(vec![0u8; n]),
                SvcMessage::from(vec![0u8; n]),
            ]
        };
        audio(1, marked(1000)).unwrap();
        // A reply of two messages, like the Formats reply, is not a packet.
        audio(1, packet(2000)).unwrap();
        for n in 1..=MAX_QUEUED_AUDIO + 5 {
            as_audio(|| audio(1, packet(n))).unwrap();
        }
        // A reply queued between packets stays too.
        audio(1, packet(3000)).unwrap();
        as_audio(|| audio(1, packet(MAX_QUEUED_AUDIO + 6))).unwrap();
        // The replies and the newest `MAX_QUEUED_AUDIO` packets are left, in order.
        assert_eq!(sizes(&receiver.recv().await), [1000]);
        assert_eq!(sizes(&receiver.recv().await), [2000, 2000]);
        assert_eq!(sizes(&receiver.recv().await), [7, 7]);
        for _ in 8..=MAX_QUEUED_AUDIO + 5 {
            receiver.recv().await;
        }
        assert_eq!(sizes(&receiver.recv().await), [3000, 3000]);
        assert_eq!(
            sizes(&receiver.recv().await),
            [MAX_QUEUED_AUDIO + 6, MAX_QUEUED_AUDIO + 6]
        );
        assert!(receiver.shared.queue.locked().entries.is_empty());
    }

    #[tokio::test]
    async fn receiving_waits_for_a_push() {
        let (uplink, mut receiver) = Uplink::new();
        let mut audio = uplink.audio();
        let waiting = tokio::spawn(async move { sizes(&receiver.recv().await) });
        tokio::task::yield_now().await;
        audio(1, marked(7)).unwrap();
        assert_eq!(waiting.await.unwrap(), [7]);
    }

    #[test]
    fn a_stopped_loop_refuses_everything() {
        let (uplink, receiver) = Uplink::new();
        let samples = uplink.samples();
        let mut audio = uplink.audio();
        drop(receiver);
        assert!(audio(1, Vec::new()).is_err());
        assert!(samples(1, Vec::new()).is_err());
    }

    #[test]
    fn the_packet_sink_marks_audio_and_nothing_else() {
        let (uplink, receiver) = Uplink::new();
        let uplink_fn = Arc::new(Mutex::new(uplink.audio()));
        let two = || vec![SvcMessage::from(vec![0u8]), SvcMessage::from(vec![0u8])];
        let through = Arc::clone(&uplink_fn);
        let mut sink = audio_packets(Box::new(move |_packet| {
            let mut send = through.lock().unwrap();
            (*send)(1, two()).unwrap();
        }));
        // Many packets fill the audio quota; the interleaved reply is of the same shape.
        for _ in 0..MAX_QUEUED_AUDIO + 10 {
            sink(vec![0]);
        }
        (*uplink_fn.lock().unwrap())(1, two()).unwrap();
        let queue = receiver.shared.queue.locked();
        assert_eq!(queue.audio, MAX_QUEUED_AUDIO);
        assert_eq!(queue.entries.len(), MAX_QUEUED_AUDIO + 1);
        assert!(queue.entries.back().is_some_and(|e| e.kind == Kind::Other));
        drop(queue);
        assert!(
            !SENDING_AUDIO.with(Cell::get),
            "the mark ends with the sink call"
        );
    }
}
