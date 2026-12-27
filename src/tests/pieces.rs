//! Content is sent in pieces. These tests send some that don't fit together.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tempfile::{TempDir, tempdir};
use tokio::time::sleep;

use super::memory::LARGE;
use super::proxy::{limit_uploads, lose_a_reply, record_traffic};
use super::requests::Forged;
use super::transfers::{into_folder, large, to_clipboard};
use super::{TestDevice, eventually};
use crate::client::Link;
use crate::clipboard::Content;
use crate::content::files::contents;
use crate::protocol::*;
use crate::util::now_ms;

struct Setup {
    a: TestDevice,
    b: TestDevice,
    temp: TempDir,
    inbox: PathBuf,
}

impl Setup {
    /// `b` always accepts what `a` sends.
    async fn new() -> Self {
        let a = TestDevice::start("a", &[]).await;
        let b = TestDevice::start("b", &[]).await;
        a.pair_with(&b).await;
        let temp = tempdir().unwrap();
        let inbox = temp.path().join("inbox");
        fs::create_dir(&inbox).unwrap();
        Self { a, b, temp, inbox }
    }

    /// Offers a text, which `b` accepts. Returns its ID.
    async fn offer(&self, size: u64, manual: bool) -> String {
        let offer = Offer::new(now_ms(), vec![Part::data(Format::Text, size)], manual);
        let answer = self.a.client().offer(&self.a.peer("b"), &offer).await;
        assert_eq!(answer.unwrap().0, Answer::Accept);
        offer.id
    }

    async fn piece(&self, id: &str, number: u64, last: bool, data: &str) -> Result<(), Refusal> {
        let piece = Forged::piece(id, number, last).sealed(&self.a, &self.b, data.as_bytes());
        piece.ask(&self.a, &self.b).await.unwrap().map(drop)
    }
}

fn invalid(result: Result<(), Refusal>, reason: &str) {
    match result {
        Err(Refusal::Invalid(found)) => assert!(found.contains(reason), "{found}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn sizes_around_the_limit_arrive_complete() {
    let _alone = LARGE.lock().await;
    let setup = Setup::new().await;
    let (address, traffic) = record_traffic(setup.b.address()).await;
    setup.a.set_addresses("b", &[&address]);
    let _receiving = setup.b.receive(into_folder(&setup.inbox)).await;
    let file = setup.inbox.join("text.txt");
    for (size, pieces) in [(PIECE - 1, 1), (PIECE, 1), (PIECE + 1, 2)] {
        // Not the same everywhere, so that a mistake in the order is noticed.
        let text: String = (0..size)
            .map(|n| char::from(b'a' + (n % 23) as u8))
            .collect();
        setup.a.send("b", Content::text(&text)).await.unwrap();
        assert!(fs::read_to_string(&file).unwrap() == text, "{size}");
        fs::remove_file(&file).unwrap();
        let traffic = std::mem::take(&mut *traffic.lock().unwrap());
        let uploads = traffic.windows(8).filter(|part| part == b"PUT /v1/");
        assert_eq!(uploads.count(), pieces, "{size}");
    }
}

#[tokio::test]
async fn a_piece_is_used_once_even_if_its_reply_is_lost() {
    let _alone = LARGE.lock().await;
    let setup = Setup::new().await;
    let (address, lost) = lose_a_reply(setup.b.address()).await;
    setup.a.set_addresses("b", &[&address]);
    let _receiving = setup.b.receive(into_folder(&setup.inbox)).await;
    let text = "0123456789".repeat(PIECE as usize / 10 + 10);
    setup.a.send("b", Content::text(&text)).await.unwrap();
    assert!(lost.load(Ordering::SeqCst));
    let files = contents(&setup.inbox).unwrap();
    assert_eq!(files.len(), 1);
    assert!(fs::read_to_string(&files[0]).unwrap() == text);
}

#[tokio::test]
async fn pieces_that_do_not_fit_end_the_transfer() {
    let setup = Setup::new().await;
    // The same piece again is fine, in the middle and at the end.
    let id = setup.offer(4, false).await;
    for _ in 0..2 {
        setup.piece(&id, 0, false, "ab").await.unwrap();
    }
    for _ in 0..2 {
        setup.piece(&id, 1, true, "cd").await.unwrap();
    }
    setup.b.receives("abcd").await;
    invalid(setup.piece(&id, 2, true, "ef").await, "after the last one");

    let missing = setup.offer(4, false).await;
    setup.piece(&missing, 0, false, "ab").await.unwrap();
    invalid(setup.piece(&missing, 2, true, "cd").await, "missing");
    // It has ended, so the right piece comes too late.
    setup.piece(&missing, 1, true, "cd").await.unwrap_err();

    let changed = setup.offer(4, false).await;
    setup.piece(&changed, 0, false, "ab").await.unwrap();
    invalid(setup.piece(&changed, 0, false, "xy").await, "twice");
    let marked = setup.offer(4, false).await;
    setup.piece(&marked, 0, false, "ab").await.unwrap();
    invalid(setup.piece(&marked, 0, true, "ab").await, "twice");

    // Also if the second one breaks off, or is too long to be the same.
    let long = setup.offer(4, false).await;
    setup.piece(&long, 0, false, "ab").await.unwrap();
    let too_long = "x".repeat(PIECE as usize + 1);
    invalid(setup.piece(&long, 0, false, &too_long).await, "more data");
    setup.piece(&long, 1, true, "cd").await.unwrap_err();

    let empty = setup.offer(4, false).await;
    invalid(setup.piece(&empty, 0, false, "").await, "empty");
    let short = setup.offer(4, false).await;
    setup.piece(&short, 0, false, "ab").await.unwrap();
    invalid(setup.piece(&short, 1, true, "c").await, "shorter");
    let long = setup.offer(4, false).await;
    setup.piece(&long, 0, false, "ab").await.unwrap();
    invalid(setup.piece(&long, 1, true, "cde").await, "more data");
    // Without the first piece, or without an offer.
    let late = setup.offer(4, false).await;
    invalid(setup.piece(&late, 1, true, "ab").await, "missing");
    let unknown = setup.piece("unknown", 0, true, "ab").await;
    assert_eq!(unknown, Err(Refusal::NotOffered));

    sleep(super::QUIET).await;
    assert_eq!(setup.b.clipboard.written(), ["abcd"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_items_can_start_at_the_same_moment() {
    let setup = Setup::new().await;
    let items = (0..8).map(|_| async {
        for _ in 0..40 {
            let id = setup.offer(2, false).await;
            setup.piece(&id, 0, true, "ab").await.unwrap();
        }
    });
    let all = futures_util::future::join_all(items);
    let in_time = tokio::time::timeout(Duration::from_secs(20), all).await;
    assert!(in_time.is_ok(), "they wait for each other");
}

#[tokio::test]
async fn nobody_can_change_the_place_of_a_piece() {
    let setup = Setup::new().await;
    let id = setup.offer(4, false).await;
    for path in [piece_path(&id, 0, true), piece_path(&id, 1, false)] {
        let mut piece = Forged::piece(&id, 0, false).sealed(&setup.a, &setup.b, b"ab");
        piece.path = path;
        let answer = piece.ask(&setup.a, &setup.b).await;
        assert_eq!(answer.unwrap_err().as_u16(), 401);
    }
}

#[tokio::test]
async fn an_item_that_is_complete_after_sync_was_turned_off_is_dropped() {
    let setup = Setup::new().await;
    let id = setup.offer(4, false).await;
    setup.piece(&id, 0, false, "ab").await.unwrap();
    setup.b.node().store.set_clipboard(false).unwrap();
    let result = setup.piece(&id, 1, true, "cd").await;
    assert!(matches!(result, Err(Refusal::Declined(_))), "{result:?}");
    setup.b.node().store.set_clipboard(true).unwrap();
    sleep(super::QUIET).await;
    assert!(setup.b.clipboard.written().is_empty() && setup.b.entries().is_empty());

    // What was sent by hand still arrives.
    let _receiving = setup.b.receive(to_clipboard()).await;
    let id = setup.offer(4, true).await;
    setup.piece(&id, 0, false, "ab").await.unwrap();
    setup.b.node().store.set_clipboard(false).unwrap();
    setup.piece(&id, 1, true, "cd").await.unwrap();
    setup.b.receives("abcd").await;
}

#[tokio::test]
async fn a_sender_that_goes_quiet_counts_as_interrupted() {
    let setup = Setup::new().await;
    // Too small for the text, which would otherwise be collected first.
    setup.b.node().store.start_history(Some(1)).unwrap();
    let _receiving = setup.b.receive(into_folder(&setup.inbox)).await;
    let id = setup.offer(4, true).await;
    setup.piece(&id, 0, false, "ab").await.unwrap();
    let left = || contents(&setup.inbox).unwrap().len();
    eventually("starting to save", || left() == 1).await;
    eventually("cleaning up", || left() == 0).await;
    eventually("noting it", || !setup.b.entries().is_empty()).await;
    let problem = setup.b.entries()[0].problem.clone().unwrap();
    assert!(problem.contains("interrupted"), "{problem}");
    // The next one gets its turn.
    let id = setup.offer(2, true).await;
    setup.piece(&id, 0, true, "ab").await.unwrap();
    assert_eq!(left(), 1);
    // A piece that comes much too late.
    sleep(Duration::from_secs(6)).await;
    let late = setup.piece(&id, 1, true, "cd").await;
    assert_eq!(late, Err(Refusal::Interrupted));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_with_an_upload_limit_is_no_problem() {
    let _alone = LARGE.lock().await;
    let setup = Setup::new().await;
    let _receiving = setup.b.receive(into_folder(&setup.inbox)).await;
    let file = large(setup.temp.path(), 100_000_000);
    let address = limit_uploads(setup.b.address(), 40_000_000).await;
    setup.a.set_addresses("b", &[&format!("http://{address}")]);
    setup.a.send_file("b", &file).await.unwrap();
    let received = fs::metadata(setup.inbox.join("large")).unwrap();
    assert_eq!(received.len(), 100_000_000);

    let address = limit_uploads(setup.b.address(), 10_000_000).await;
    setup.a.set_addresses("b", &[&format!("http://{address}")]);
    let error = setup.a.send_file("b", &file).await.unwrap_err().to_string();
    assert!(error.contains("at least 33MB"), "{error}");
}
