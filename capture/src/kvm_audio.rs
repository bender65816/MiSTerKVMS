//! HDMI audio of a network KVM (PiKVM, JetKVM). It comes over a connection
//! of its own, so it can end while the video carries on (the KVM's audio
//! service restarts, SSH drops). A card's audio only comes back with its
//! video, so this one reconnects by itself.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::{clock, AudioCapture, AudioChunk, CaptureError};

/// How long to wait before connecting again.
const RETRY: Duration = Duration::from_secs(3);
/// How often to look whether the reader is gone.
const CHECK: Duration = Duration::from_millis(200);

/// One attempt: its PCM, and the flag that ends it.
pub(crate) type Attempt<P> = (Receiver<Result<P, String>>, Arc<AtomicBool>);
/// Channels, rate and interleaved samples.
pub(crate) type Pcm = (u16, u32, Vec<i16>);

/// Capture 48 kHz stereo from `start`, starting it again whenever it ends.
/// Errors reach the reader (`AudioCapture::recovers` tells it to go on).
pub(crate) fn open<P: Send + 'static>(
    name: String,
    start: impl Fn() -> Result<Attempt<P>, String> + Send + 'static,
    pcm: fn(P) -> Pcm,
) -> Result<AudioCapture, CaptureError> {
    open_with_retry(name, start, pcm, RETRY)
}

fn open_with_retry<P: Send + 'static>(
    name: String,
    start: impl Fn() -> Result<Attempt<P>, String> + Send + 'static,
    pcm: fn(P) -> Pcm,
    retry: Duration,
) -> Result<AudioCapture, CaptureError> {
    let (tx, rx) = mpsc::sync_channel::<Result<AudioChunk, CaptureError>>(256);
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    thread::Builder::new()
        .name(name)
        .spawn(move || {
            // False: nobody is reading any more.
            let send = |r| !matches!(tx.try_send(r), Err(TrySendError::Disconnected(_)));
            while !stopped.load(Ordering::Relaxed) {
                let why = match start() {
                    Ok((pcm_rx, attempt)) => {
                        let why = loop {
                            if stopped.load(Ordering::Relaxed) {
                                break None;
                            }
                            match pcm_rx.recv_timeout(CHECK) {
                                Ok(Ok(p)) => {
                                    let (channels, rate, samples) = pcm(p);
                                    let frames = samples.len() as i64 / channels.max(1) as i64;
                                    let timestamp = clock::now_100ns() - frames * 10_000_000 / rate.max(1) as i64;
                                    if !send(Ok(AudioChunk { channels, rate, samples, timestamp })) {
                                        break None;
                                    }
                                }
                                Ok(Err(e)) => break Some(e),
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => break Some("audio stopped".into()),
                            }
                        };
                        attempt.store(true, Ordering::Relaxed);
                        why
                    }
                    Err(e) => Some(e),
                };
                let Some(e) = why else { break };
                if !send(Err(CaptureError::Lost(e))) {
                    break;
                }
                let until = Instant::now() + retry;
                while Instant::now() < until && !stopped.load(Ordering::Relaxed) {
                    thread::sleep(CHECK.min(retry));
                }
            }
            stopped.store(true, Ordering::Relaxed);
        })
        .map_err(|e| CaptureError::Other(format!("audio thread: {e}")))?;
    Ok(AudioCapture::reconnecting(rx, stop, 2, 48_000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn audio_comes_back_after_it_drops() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();
        let start = move || {
            count.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(vec![1i16; 960])).unwrap();
            tx.send(Err("hung up".to_string())).unwrap();
            Ok((rx, Arc::new(AtomicBool::new(false))))
        };
        let cap = open_with_retry("test".into(), start, |s| (2, 48_000, s), Duration::from_millis(1)).unwrap();
        let wait = Duration::from_secs(5);
        for _ in 0..2 {
            assert_eq!(cap.next_chunk(wait).unwrap().unwrap().samples.len(), 960);
            assert!(cap.next_chunk(wait).is_err());
            assert!(cap.recovers());
        }
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn dropping_the_capture_ends_the_attempt() {
        let attempt = Arc::new(AtomicBool::new(false));
        let flag = attempt.clone();
        let (tx, rx) = mpsc::channel::<Result<Vec<i16>, String>>();
        let rx = std::sync::Mutex::new(Some(rx));
        let start = move || Ok((rx.lock().unwrap().take().ok_or("once")?, flag.clone()));
        let cap = open("test".into(), start, |s| (2, 48_000, s)).unwrap();
        thread::sleep(Duration::from_millis(50));
        drop(cap);
        let until = Instant::now() + Duration::from_secs(5);
        while !attempt.load(Ordering::Relaxed) && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(attempt.load(Ordering::Relaxed));
        drop(tx);
    }
}
