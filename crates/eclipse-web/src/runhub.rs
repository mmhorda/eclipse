//! `#1601`: one chat run's frames, kept so a page that reloaded can read what it missed.
//!
//! The shape is Hermes' (`tui_gateway/event_replay.py`): every frame of a run carries a monotonic
//! `seq` and lands in a bounded ring, and a reader asks for everything after the last seq it saw.
//! That is what lets a run outlive the response that started it. `#851` had the opposite rule —
//! the response body carried a guard that cancelled the run when the page went away — and the
//! only way to withdraw it without leaving unattended turns behind was to make the page able to
//! come back. This module is that half.
//!
//! Two numbers bound the ring, because they bound different things: a token is one frame, and a
//! tool result is also one frame but a million times bigger. Past either bound the oldest frames
//! go, and an attachment that asks for one of them is told where the transcript now starts
//! instead of being handed a transcript with a silent hole in it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::Notify;

/// One frame of a run, as the page receives it: the SSE event name and its JSON body.
///
/// The body is kept parsed rather than as bytes: an attachment builds its `Event` from it, and
/// the accounting below measures the serialized size, so a ring cannot pretend a big tool result
/// is small by holding it as a `Value` that is cheap to clone.
#[derive(Clone)]
pub struct Frame {
    pub name: &'static str,
    pub data: serde_json::Value,
}

/// How many frames one run may keep. A long turn emits one frame per token (`md`), so this is
/// many minutes of streaming — well past the point where a page that stayed away that long would
/// rather read the stored transcript.
const MAX_FRAMES: usize = 65_536;

/// How many bytes one run's frames may keep, measured on the serialized body. Same reasoning, in
/// the unit that actually costs memory.
const MAX_BYTES: usize = 8 * 1024 * 1024;

/// What one read of the ring answers: the frames from the requested seq on, whether the run is
/// over, and the newest seq that has already been dropped.
pub struct Reading {
    pub frames: Vec<(u64, Frame)>,
    pub finished: bool,
    /// The newest seq no longer in the ring. An attachment that asked for it or anything older
    /// has a hole to admit to.
    pub evicted_through: u64,
}

pub struct Hub {
    run_id: String,
    session: String,
    /// The store row the run's own user message got. The page paints `seq <= start_seq` from the
    /// transcript and takes everything after it from this ring, so a reattached pane shows no row
    /// twice.
    start_seq: u64,
    /// The seq the next frame will carry. Numbering starts at 1, so `since=0` means "from the
    /// beginning" and 0 is never a real frame.
    next: AtomicU64,
    ring: Mutex<Ring>,
    finished: AtomicBool,
    notify: Notify,
    /// `#1674`: how many pages are reading this run right now. A run nobody is reading still spends
    /// model requests and holds a chat slot, so the front that started it watches this number.
    readers: AtomicUsize,
}

#[derive(Default)]
struct Ring {
    frames: VecDeque<(u64, Frame)>,
    bytes: usize,
    evicted_through: u64,
}

impl Hub {
    pub fn new(run_id: String, session: String, start_seq: u64) -> Self {
        Self {
            run_id,
            session,
            start_seq,
            next: AtomicU64::new(1),
            ring: Mutex::new(Ring::default()),
            finished: AtomicBool::new(false),
            notify: Notify::new(),
            readers: AtomicUsize::new(0),
        }
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn start_seq(&self) -> u64 {
        self.start_seq
    }

    /// Add one frame, evicting the oldest while either bound is exceeded. The seq is assigned
    /// here, under the same lock that stores the frame, so two senders cannot reorder the stream.
    pub fn push(&self, frame: Frame) {
        let size = serde_json::to_string(&frame.data)
            .map(|s| s.len())
            .unwrap_or(0);
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.next.fetch_add(1, Ordering::SeqCst);
        ring.frames.push_back((seq, frame));
        ring.bytes += size;
        while ring.frames.len() > MAX_FRAMES || (ring.bytes > MAX_BYTES && ring.frames.len() > 1) {
            if let Some((old, dropped)) = ring.frames.pop_front() {
                ring.bytes = ring.bytes.saturating_sub(
                    serde_json::to_string(&dropped.data)
                        .map(|s| s.len())
                        .unwrap_or(0),
                );
                ring.evicted_through = old;
            }
        }
        drop(ring);
        self.notify.notify_waiters();
    }

    /// The run's last sender is gone: nothing more will arrive, so a reader that has reached the
    /// end is done rather than parked.
    pub fn finish(&self) {
        self.finished.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// Up to `limit` frames from `since` (inclusive) on. `since` is the seq the reader wants next;
    /// a reader that has seen nothing asks for 0 and is served from the first frame still held.
    ///
    /// Bounded on purpose: a reader attaching to a long run walks its replay in batches instead of
    /// the server copying the whole log for it.
    pub fn after(&self, since: u64, limit: usize) -> Reading {
        let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        Reading {
            frames: ring
                .frames
                .iter()
                .filter(|(seq, _)| *seq >= since.max(1))
                .take(limit)
                .cloned()
                .collect(),
            finished: self.is_finished(),
            evicted_through: ring.evicted_through,
        }
    }

    /// One reader of this run, counted until the guard is dropped — which happens when the page's
    /// stream is (`#1674`). The count is what tells a reload, which comes back in a second, from a
    /// tab that was closed for good.
    pub fn reader(self: &Arc<Self>) -> Reader {
        self.readers.fetch_add(1, Ordering::SeqCst);
        Reader(self.clone())
    }

    /// How many pages are attached right now.
    pub fn readers(&self) -> usize {
        self.readers.load(Ordering::SeqCst)
    }

    /// A future that resolves when a frame is pushed or the run finishes.
    ///
    /// `#1673`: this returns the *un-polled* `Notified`, and a caller that means to read the ring
    /// first must `enable()` it before that read. `Notify::notified()` registers its waiter when it
    /// is first polled, and `notify_waiters` leaves no permit behind — so a reader that awaits after
    /// the push misses that push entirely, and if the push was `finish` it never wakes at all.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// A future that resolves when a frame is pushed or the run finishes.
    ///
    /// Taken *before* the ring is read, so a frame pushed between the read and the wait wakes the
    /// reader that read — provided the caller polls it, which [`Self::notified`] says more about.
    pub async fn changed(&self) {
        self.notify.notified().await;
    }
}

/// One page reading a run's frames, counted while it exists (`#1674`).
pub struct Reader(Arc<Hub>);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Frame {
    pub fn new(name: &'static str, data: serde_json::Value) -> Self {
        Self { name, data }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(text: &str) -> Frame {
        Frame::new("md", serde_json::json!({ "text": text }))
    }

    #[test]
    fn frames_are_numbered_from_one_and_read_back_in_order() {
        let hub = Hub::new("r".into(), "s".into(), 0);
        for text in ["a", "b", "c"] {
            hub.push(frame(text));
        }
        let read = hub.after(0, usize::MAX);
        let seqs: Vec<u64> = read.frames.iter().map(|(seq, _)| *seq).collect();
        assert_eq!(seqs, vec![1, 2, 3]);
        assert!(!read.finished);
        // A reader that has drawn three asks for the fourth, and the ring answers with nothing
        // rather than with the three it already has.
        assert!(hub.after(4, usize::MAX).frames.is_empty());
        // And one that has drawn two asks for the third.
        assert_eq!(hub.after(3, usize::MAX).frames.len(), 1);
    }

    #[test]
    fn the_ring_drops_the_oldest_frames_and_says_where_it_now_starts() {
        let hub = Hub::new("r".into(), "s".into(), 0);
        // A body big enough that MAX_BYTES is crossed a few times over.
        let big = "x".repeat(1024 * 1024);
        for _ in 0..12 {
            hub.push(frame(&big));
        }
        let read = hub.after(0, usize::MAX);
        assert!(
            read.evicted_through > 0,
            "the byte bound never fired: {} frames",
            read.frames.len()
        );
        assert!(
            read.frames.first().map(|(seq, _)| *seq) > Some(1),
            "the oldest frames went"
        );
        // The hole is named, not silent: the first seq still held is one past what was dropped.
        assert_eq!(
            read.frames.first().map(|(seq, _)| *seq),
            Some(read.evicted_through + 1)
        );
        // A reader that is up to date is unaffected: it asks for the newest seq and waits.
        let newest = read.frames.last().map(|(seq, _)| *seq).unwrap();
        assert!(hub.after(newest + 1, usize::MAX).frames.is_empty());
    }

    #[test]
    fn a_finished_run_answers_with_its_last_frames_and_says_it_is_done() {
        let hub = Hub::new("r".into(), "s".into(), 7);
        hub.push(frame("bye"));
        hub.finish();
        let read = hub.after(0, usize::MAX);
        assert!(read.finished);
        assert_eq!(read.frames.len(), 1);
        assert_eq!(hub.start_seq(), 7);
    }

    /// `#1673`: the wakeup a reader takes before reading the ring is only a wakeup once it has been
    /// registered, and `Notify::notified` registers on its first poll. `notify_waiters` stores no
    /// permit, so a push that lands between the read and the first poll is simply lost — and if it
    /// was `finish`, the reader waits for a frame that will never come. `enable` registers here.
    #[tokio::test]
    async fn a_wakeup_enabled_before_the_push_is_woken_by_it() {
        let hub = Hub::new("r".into(), "s".into(), 0);
        let mut waiter = Box::pin(hub.notified());
        assert!(
            !waiter.as_mut().enable(),
            "nothing has happened yet, so the wakeup is armed and not yet fired"
        );
        hub.push(frame("a"));
        tokio::time::timeout(std::time::Duration::from_millis(50), waiter)
            .await
            .expect("the push woke the waiter that was registered before it");
    }

    /// `#1674`: a reader is counted while its page is attached and not a moment longer, which is
    /// what lets the run tell a reload from a tab that was closed for good.
    #[test]
    fn a_reader_is_counted_until_its_page_goes() {
        let hub = std::sync::Arc::new(Hub::new("r".into(), "s".into(), 0));
        assert_eq!(hub.readers(), 0);
        let one = hub.reader();
        let two = hub.reader();
        assert_eq!(
            hub.readers(),
            2,
            "two pages, two readers — a second tab reattaches"
        );
        drop(one);
        assert_eq!(
            hub.readers(),
            1,
            "the tab that went is not a reader any more"
        );
        drop(two);
        assert_eq!(hub.readers(), 0);
    }

    /// And the finish that would otherwise hang a tab is a wakeup too.
    #[tokio::test]
    async fn a_finish_enabled_before_it_is_a_wakeup() {
        let hub = Hub::new("r".into(), "s".into(), 0);
        let mut waiter = Box::pin(hub.notified());
        waiter.as_mut().enable();
        hub.finish();
        tokio::time::timeout(std::time::Duration::from_millis(50), waiter)
            .await
            .expect("the finish woke the waiter");
        assert!(hub.is_finished());
    }
}
