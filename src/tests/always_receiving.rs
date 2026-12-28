//! `beam inbox`.

use std::fs;
use std::path::{Path, PathBuf};

use tempfile::{TempDir, tempdir};
use tokio::time::sleep;

use super::requests::Forged;
use super::transfers::{into_folder, large, to_clipboard, write};
use super::{QUIET, TestDevice, eventually};
use crate::cli::inbox;
use crate::cli::send::inbox::deliver;
use crate::client::Link;
use crate::clipboard::Content;
use crate::content::files::contents;
use crate::protocol::{Answer, Format, Offer, Part, Refusal};
use crate::receiving::Options;
use crate::util::now_ms;

impl TestDevice {
    /// Runs `beam inbox on --from a`, which has to end by itself.
    async fn approve_a(&self, folder: Option<&Path>, clipboard: bool) {
        let folder = folder.map(PathBuf::from);
        let on = inbox::on(&self.home, folder, clipboard, vec!["a".into()]);
        on.await.unwrap();
    }

    async fn refusal(&self, content: Content) -> String {
        self.send("b", content).await.unwrap_err().to_string()
    }
}

/// Two paired devices as they are after installing beam, and an empty folder.
async fn pair(settings: &[(&str, &str)]) -> (TestDevice, TestDevice, TempDir, PathBuf) {
    let a = TestDevice::start_plain("a", &[]).await;
    let b = TestDevice::start_plain("b", settings).await;
    a.pair_with(&b).await;
    let temp = tempdir().unwrap();
    let inbox = fs::canonicalize(temp.path()).unwrap().join("inbox");
    fs::create_dir(&inbox).unwrap();
    (a, b, temp, inbox)
}

fn names(folder: &Path) -> Vec<String> {
    let paths = contents(folder).unwrap();
    let names = paths.iter().filter_map(|path| path.file_name()?.to_str());
    names.map(str::to_owned).collect()
}

#[tokio::test]
async fn an_approved_peer_can_send_at_any_time() {
    let (a, mut b, temp, inbox) = pair(&[]).await;
    let report = write(temp.path(), "report.pdf", "x");
    assert!(a.refusal(Content::text("x")).await.contains("beam receive"));

    b.approve_a(Some(&inbox), false).await;
    a.send_file("b", &report).await.unwrap();
    assert_eq!(names(&inbox), ["report.pdf"]);
    a.send("b", Content::text("hi")).await.unwrap();
    assert_eq!(fs::read(inbox.join("text.txt")).unwrap(), b"hi");
    assert!(b.clipboard.written().is_empty());

    // Also after a restart, and under another name.
    b.restart(&[]).await;
    a.set_addresses("b", &[&b.address()]);
    b.node().db.rename_peer("a", "laptop").unwrap();
    a.send_file("b", &report).await.unwrap();
    assert_eq!(names(&inbox).len(), 3);
    b.node().db.rename_peer("laptop", "a").unwrap();

    // A new approval replaces the old one.
    b.approve_a(None, true).await;
    assert_eq!(b.node().db.approvals().unwrap().len(), 1);
    a.send("b", Content::text("to paste")).await.unwrap();
    b.receives("to paste").await;
    a.send_file("b", &report).await.unwrap();
    eventually("receiving the file", || {
        b.files().iter().any(|path| path.ends_with("report.pdf"))
    })
    .await;
    assert_eq!(names(&inbox).len(), 3);
    // Without a history, there is no record of any of this.
    assert!(a.entries().is_empty() && b.entries().is_empty());
}

#[tokio::test]
async fn only_approved_peers_can_send() {
    let (a, b, _temp, inbox) = pair(&[]).await;
    let c = TestDevice::start_plain("c", &[]).await;
    c.pair_with(&b).await;
    b.approve_a(Some(&inbox), false).await;
    let error = c.refusal(Content::text("x")).await;
    assert!(error.contains("isn't receiving"), "{error}");

    assert!(b.node().db.stop_approving("a").unwrap());
    assert!(
        a.refusal(Content::text("x"))
            .await
            .contains("isn't receiving")
    );
    // It isn't approved again just because it is paired again.
    b.approve_a(Some(&inbox), false).await;
    b.node().db.remove_peer("a").unwrap();
    assert!(a.refusal(Content::text("x")).await.contains("isn't paired"));
    b.pair_with(&a).await;
    assert!(
        a.refusal(Content::text("x"))
            .await
            .contains("isn't receiving")
    );
    assert!(names(&inbox).is_empty());

    let peers = vec!["c".into(), "nobody".into()];
    let error = inbox::on(&b.home, None, true, peers).await.unwrap_err();
    assert!(error.to_string().contains("no peer named nobody"));
    assert!(b.node().db.approvals().unwrap().is_empty());

    // Several in one command, and naming one twice changes nothing.
    let peers = ["c", "a", "c"].map(String::from).to_vec();
    let on = inbox::on(&b.home, Some(inbox.clone()), false, peers);
    on.await.unwrap();
    assert_eq!(b.node().db.approvals().unwrap().len(), 2);
    for device in [&a, &c] {
        device.send("b", Content::text("x")).await.unwrap();
    }
    assert_eq!(names(&inbox).len(), 2);
}

#[tokio::test]
async fn a_folder_that_cannot_be_used_is_explained() {
    use std::os::unix::fs::PermissionsExt;
    let (a, b, temp, inbox) = pair(&[]).await;
    b.approve_a(Some(&inbox), false).await;
    fs::remove_dir(&inbox).unwrap();
    let error = a.refusal(Content::text("x")).await;
    assert_eq!(error, "b declined it: its folder is gone");
    assert!(!inbox.exists());

    let locked = temp.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let peers = vec!["a".into()];
    let result = inbox::on(&b.home, Some(locked.clone()), false, peers).await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("may not save files in"), "{error}");
    assert!(
        a.refusal(Content::text("x"))
            .await
            .contains("could not save it")
    );
    // It is saved though, so that allowing it is all that is left to do.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    a.send("b", Content::text("x")).await.unwrap();
    assert_eq!(names(&locked), ["text.txt"]);
}

#[tokio::test]
async fn an_open_receive_goes_first_unless_it_is_busy() {
    let (a, b, temp, inbox) = pair(&[]).await;
    let c = TestDevice::start_plain("c", &[]).await;
    c.pair_with(&b).await;
    b.approve_a(Some(&inbox), false).await;
    let open = temp.path().join("open");
    fs::create_dir(&open).unwrap();

    let receiving = b.receive(into_folder(&open)).await;
    a.send("b", Content::text("1")).await.unwrap();
    assert_eq!((names(&open).len(), names(&inbox).len()), (1, 0));

    // While it is busy, the approval is used. That also takes one thing at a time.
    let file = large(temp.path(), 500_000_000_000);
    let send = || {
        let (node, content) = (a.node().clone(), Content::Files(vec![file.clone()]));
        tokio::spawn(async move { deliver(node, "b", content, false).await })
    };
    let first = send();
    eventually("using the open one", || names(&open).len() == 2).await;
    let second = send();
    eventually("using the approval", || names(&inbox).len() == 1).await;
    assert!(a.refusal(Content::text("2")).await.contains("busy"));
    first.abort();
    second.abort();
    eventually("stopping both", || {
        (names(&open).len(), names(&inbox).len()) == (1, 0)
    })
    .await;
    receiving.abort();
    let _ = receiving.await;
    sleep(QUIET).await;

    let only_c = Options {
        from: Some("c".into()),
        ..into_folder(&open)
    };
    let _receiving = b.receive(only_c).await;
    a.send("b", Content::text("3")).await.unwrap();
    assert_eq!((names(&open).len(), names(&inbox).len()), (1, 1));
}

#[tokio::test]
async fn items_accepted_for_the_same_open_receive_find_another_place() {
    let (a, b, temp, inbox) = pair(&[]).await;
    let c = TestDevice::start_plain("c", &[]).await;
    c.pair_with(&b).await;
    let folder = Some(inbox.clone());
    let on = inbox::on(&b.home, folder, false, vec!["c".into()]);
    on.await.unwrap();
    let open = temp.path().join("open");
    fs::create_dir(&open).unwrap();
    let _receiving = b.receive(into_folder(&open)).await;

    // Both are accepted before either of them starts.
    let offer = || Offer::new(now_ms(), vec![Part::data(Format::Text, 2)], true);
    let [first, second, third, fourth] = [(); 4].map(|()| offer());
    for (device, offer) in [(&a, &first), (&c, &second), (&a, &third), (&c, &fourth)] {
        let answer = device.client().offer(&device.peer("b"), offer).await;
        assert_eq!(answer.unwrap().0, Answer::Accept);
    }
    let send = async |device: &TestDevice, offer: &Offer, number, last, data: &[u8]| {
        let piece = Forged::piece(&offer.id, number, last).sealed(device, &b, data);
        piece.ask(device, &b).await.unwrap()
    };
    send(&a, &first, 0, false, b"1").await.unwrap();
    send(&c, &second, 0, true, b"ab").await.unwrap();
    assert_eq!(names(&inbox), ["text.txt"]);
    // Without an approval there is no other place.
    let refused = send(&a, &third, 0, true, b"ab").await;
    let busy = "declined it: busy with another transfer".into();
    assert_eq!(refused.unwrap_err(), Refusal::Declined(busy));
    // What is wrong with the other place is what matters.
    fs::remove_dir_all(&inbox).unwrap();
    let refused = send(&c, &fourth, 0, true, b"ab").await;
    let gone = "declined it: its folder is gone".into();
    assert_eq!(refused.unwrap_err(), Refusal::Declined(gone));
    send(&a, &first, 1, true, b"2").await.unwrap();
    assert_eq!(fs::read(open.join("text.txt")).unwrap(), b"12");
}

#[tokio::test]
async fn the_history_keeps_texts_over_the_clipboard_limit_that_were_saved() {
    let (a, b, _temp, inbox) = pair(&[("max_item_size", "100B")]).await;
    b.node().store.start_history(Some(200)).unwrap();
    b.approve_a(Some(&inbox), false).await;
    let text = "x".repeat(101);
    a.send("b", Content::text(&text)).await.unwrap();
    let entry = &b.entries()[0];
    assert!(entry.kept && entry.preview.as_ref() == Some(&text));
    let kept = b.node().store.read(&entry.id).unwrap();
    assert_eq!(kept.unwrap(), text.as_bytes());
    // Only its details, because it is larger than the history.
    a.send("b", Content::text(&"y".repeat(201))).await.unwrap();
    assert!(!b.entries()[0].kept && b.entries()[1].kept);
}

#[tokio::test]
async fn limits_are_those_of_an_open_receive() {
    let settings = [("max_item_size", "100B"), ("min_free_space", "1MB")];
    let (a, b, temp, inbox) = pair(&settings).await;
    let file = write(temp.path(), "file", [1; 101]);
    b.approve_a(Some(&inbox), false).await;
    b.node().db.set_paused(true).unwrap();
    b.machine.set(Some((1, false)), 1_000_100);
    let send = || a.send_file("b", &file);
    let error = send().await.unwrap_err().to_string();
    assert!(error.contains("low disk space"), "{error}");
    b.machine.set(Some((1, false)), 1_000_101);
    send().await.unwrap();

    b.approve_a(None, true).await;
    let error = send().await.unwrap_err().to_string();
    assert!(error.contains("only takes up to 100B"), "{error}");
    // Another limit applies to the folder, also if the files go to the clipboard from there.
    b.approve_a(Some(&inbox), true).await;
    send().await.unwrap();
    assert_eq!(names(&inbox), ["file", "file (2)"]);
    eventually("pointing to it", || b.files() == [inbox.join("file (2)")]).await;
    let _receiving = b.receive(to_clipboard()).await;
}
