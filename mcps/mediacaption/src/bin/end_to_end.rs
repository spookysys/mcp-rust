//! A real, manual end-to-end check against the daemon this session already has running: real
//! ffmpeg, real tesseract, and a real ask of whatever provider the `immediate` and `batch` slots
//! point at. It costs whatever that provider charges, so it is never part of `cargo test` and
//! nothing here runs it automatically. Run it yourself with:
//!
//!     cargo run -p mediacaption --bin end_to_end
//!
//! It needs a provider configured and both slots chosen (README, "Setup"), and `XDG_RUNTIME_DIR`
//! set, which a normal desktop session already has.
//!
//! What it checks:
//! - a `caption` of one item of each of the five kinds, all succeeding with a non-empty caption;
//! - a repeat of each one is a hit (same caption, `hits` up by one, `asks` unchanged) rather than a
//!   second ask;
//! - two calls for the same never-seen file fired close together, one by path and one right after
//!   by hash alone: both must come back `done` with the same caption, and `inspect` must show the
//!   model was asked exactly once - the second call waits on the first's claim rather than asking
//!   again or reporting the item missing;
//! - a `batch` call reserves an item; naming the same item again, by hash, reads `batched` rather
//!   than submitting it a second time; a `caption` call on that still-batched item takes the
//!   reservation away and answers `done` at once;
//! - a `batch` call naming one already-`done` item and one fresh one: the done one comes back with
//!   its caption inside that same reply (a hit within a batch call), the fresh one comes back
//!   `batched`.
//!
//! What a real day-long wait would let this also check, left undone because a routine run cannot
//! afford to wait a day:
//! - collecting a batch's real result once the provider has actually finished it (up to 48 h for
//!   Gemini, 24 h for OpenAI);
//! - the caption a completed batch stores matching what the immediate model would have said;
//! - a batch's expiry past those same windows.
//!
//! The polling and piggyback logic that leads up to those - due time, a stale poll, an expired
//! batch closing - is already proven against a fake provider with a forged clock in
//! `tests/daemon.rs`, which is what this file does not repeat. Forging timestamps in this
//! machine's real table, the way that suite forges them in a throwaway one, would risk a real
//! in-flight batch; this file only ever calls the tools a real client would.
//!
//! Every item this makes, it removes again with `forget`, before it starts and after it ends,
//! pass or fail - a panic from a failed assertion is caught so cleanup still runs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use mcp::testing::{Conn, dial};
use mcp::{Value, json};

fn main() {
    let fixtures = Fixtures::build();

    println!("== forgetting anything an earlier run left behind ==");
    fixtures.forget_all();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&fixtures)));

    println!("\n== cleaning up ==");
    fixtures.forget_all();

    match outcome {
        Ok(()) => println!("\nAll scenarios passed."),
        Err(_) => {
            eprintln!("\nFAILED - see the assertion above.");
            std::process::exit(1);
        }
    }
}

fn run(f: &Fixtures) {
    one_of_each_kind(f);
    a_repeat_is_a_hit(f);
    a_race_by_path_then_by_hash(&f.race);
    // `batch_a` ends this scenario `done`, pre-empted from its own reservation, which is exactly
    // the already-finished item the next scenario needs.
    a_batch_reservation_and_a_pre_empting_caption(&f.batch_a);
    a_mixed_batch_with_a_hit_in_it(&f.batch_a, &f.batch_b);
}

// ---- the scenarios ----------------------------------------------------------------------------

fn one_of_each_kind(f: &Fixtures) {
    println!("\n== one caption of each kind ==");
    let mut conn = bare();
    for fx in f.one_of_each_kind() {
        let reply = conn.tool(
            "caption",
            json!({ "kind": fx.kind, "path": path_str(&fx.path) }),
        );
        assert_eq!(reply["result"]["isError"], false, "{}: {reply}", fx.kind);
        let item = &reply["result"]["structuredContent"];
        assert_eq!(item["state"], "done", "{} did not finish: {item}", fx.kind);
        let caption = item["caption"].as_str().unwrap_or_else(|| panic!("{} has no caption: {item}", fx.kind));
        assert!(!caption.is_empty(), "{}: an empty caption", fx.kind);
        println!("  {:<8} ok - {} characters", fx.kind, caption.len());
    }
}

fn a_repeat_is_a_hit(f: &Fixtures) {
    println!("\n== a repeat is a hit, not a second ask ==");
    let mut conn = bare();
    for fx in f.one_of_each_kind() {
        let before = inspect_one(&mut conn, fx.kind, &fx.sha256);
        let hits_before = before["hits"].as_i64().expect("hits");
        let asks_before = before["asks"].as_i64().expect("asks");
        let first_caption = before["caption"].as_str().expect("a caption already there").to_owned();

        let reply = conn.tool("caption", json!({ "kind": fx.kind, "sha256": fx.sha256 }));
        assert_eq!(reply["result"]["isError"], false, "{}: {reply}", fx.kind);
        let item = &reply["result"]["structuredContent"];
        assert_eq!(item["state"], "done", "{}: {item}", fx.kind);
        assert_eq!(
            item["caption"].as_str().unwrap_or(""),
            first_caption,
            "{}: a hit came back with a different caption",
            fx.kind
        );

        let after = inspect_one(&mut conn, fx.kind, &fx.sha256);
        assert_eq!(
            after["hits"].as_i64().expect("hits"),
            hits_before + 1,
            "{}: no hit was counted",
            fx.kind
        );
        assert_eq!(
            after["asks"].as_i64().expect("asks"),
            asks_before,
            "{}: a hit asked the model again",
            fx.kind
        );
        println!("  {:<8} ok - hit, no new ask", fx.kind);
    }
}

fn a_race_by_path_then_by_hash(fx: &Fixture) {
    println!("\n== two calls for a fresh file, close together: one by path, one right after by hash ==");
    let path = path_str(&fx.path);
    let kind = fx.kind;
    let sha256 = fx.sha256.clone();

    let (by_path, by_hash) = std::thread::scope(|scope| {
        let a = scope.spawn(|| {
            let mut conn = bare();
            conn.tool("caption", json!({ "kind": kind, "path": path }))
        });
        // A stagger, not a wait: long enough that the path call has taken its claim on the item
        // before the hash-only call arrives, without which there would be nothing yet for the
        // second call to find and latch onto.
        std::thread::sleep(Duration::from_millis(50));
        let b = scope.spawn(|| {
            let mut conn = bare();
            conn.tool("caption", json!({ "kind": kind, "sha256": sha256 }))
        });
        (a.join().expect("the path call"), b.join().expect("the hash call"))
    });

    for (label, reply) in [("by path", &by_path), ("by hash", &by_hash)] {
        assert_eq!(reply["result"]["isError"], false, "{label}: {reply}");
        assert_eq!(
            reply["result"]["structuredContent"]["state"],
            "done",
            "{label} did not finish: {reply}"
        );
    }
    let caption_a = by_path["result"]["structuredContent"]["caption"].as_str().unwrap_or("");
    let caption_b = by_hash["result"]["structuredContent"]["caption"].as_str().unwrap_or("");
    assert_eq!(caption_a, caption_b, "the two calls came back with different captions");
    assert!(!caption_a.is_empty());

    let item = inspect_one(&mut bare(), fx.kind, &fx.sha256);
    assert_eq!(
        item["asks"].as_i64().expect("asks"),
        1,
        "the model was asked more than once for one file: {item}"
    );
    println!("  ok - both calls answered the same caption, and the model was asked exactly once");
}

fn a_batch_reservation_and_a_pre_empting_caption(fx: &Fixture) {
    println!("\n== a batch reservation, named again, then taken by an immediate caption ==");
    let mut conn = bare();

    let first = conn.tool(
        "batch",
        json!({ "items": [{ "kind": fx.kind, "path": path_str(&fx.path) }] }),
    );
    assert_eq!(first["result"]["isError"], false, "{first}");
    let item = &first["result"]["structuredContent"]["items"][0];
    assert_eq!(item["state"], "batched", "a fresh batch item did not read `batched`: {item}");
    println!("  submitted - state is `batched`");

    let again = conn.tool(
        "batch",
        json!({ "items": [{ "kind": fx.kind, "sha256": fx.sha256 }] }),
    );
    assert_eq!(again["result"]["isError"], false, "{again}");
    let item = &again["result"]["structuredContent"]["items"][0];
    assert_eq!(
        item["state"], "batched",
        "naming the same item again did not read `batched`: {item}"
    );
    println!("  named again by hash - still `batched`, not submitted a second time");

    let now = conn.tool("caption", json!({ "kind": fx.kind, "sha256": fx.sha256 }));
    assert_eq!(now["result"]["isError"], false, "{now}");
    let item = &now["result"]["structuredContent"];
    assert_eq!(item["state"], "done", "caption did not take the reservation away: {item}");
    assert!(!item["caption"].as_str().unwrap_or("").is_empty());
    println!("  caption on the batched item - took the reservation away and answered `done`");
}

fn a_mixed_batch_with_a_hit_in_it(done_fx: &Fixture, fresh_fx: &Fixture) {
    println!("\n== a batch call naming one done item and one fresh one ==");
    let mut conn = bare();
    let reply = conn.tool(
        "batch",
        json!({ "items": [
            { "kind": done_fx.kind, "sha256": done_fx.sha256 },
            { "kind": fresh_fx.kind, "path": path_str(&fresh_fx.path) },
        ]}),
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let items = reply["result"]["structuredContent"]["items"]
        .as_array()
        .expect("items");
    let done_item = items
        .iter()
        .find(|i| i["sha256"] == json!(done_fx.sha256))
        .expect("the done item in the reply");
    let fresh_item = items
        .iter()
        .find(|i| i["sha256"] == json!(fresh_fx.sha256))
        .expect("the fresh item in the reply");
    assert_eq!(
        done_item["state"], "done",
        "the already-done item was not a hit inside the batch call: {done_item}"
    );
    assert!(!done_item["caption"].as_str().unwrap_or("").is_empty());
    assert_eq!(
        fresh_item["state"], "batched",
        "the fresh item in a mixed call was not queued: {fresh_item}"
    );
    println!("  ok - the done item came back with its caption at once, the fresh one queued");
}

// ---- connecting to the daemon this session already has running --------------------------------

fn runtime_dir() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        eprintln!("XDG_RUNTIME_DIR is not set; run this from a normal desktop session");
        std::process::exit(2);
    });
    PathBuf::from(dir)
}

fn bare() -> Conn {
    let mut conn = dial(&runtime_dir().join("mcp-mediacaption.sock"));
    conn.open();
    conn
}

fn admin() -> Conn {
    let mut conn = dial(&runtime_dir().join("mcp-mediacaption-admin.sock"));
    conn.open();
    conn
}

fn inspect_one(conn: &mut Conn, kind: &str, sha256: &str) -> Value {
    let reply = conn.tool("inspect", json!({ "items": [{ "kind": kind, "sha256": sha256 }] }));
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    reply["result"]["structuredContent"]["items"][0].clone()
}

fn path_str(path: &Path) -> String {
    path.to_str().expect("a UTF-8 path").to_owned()
}

// ---- the fixtures -------------------------------------------------------------------------------

struct Fixture {
    kind: &'static str,
    path: PathBuf,
    sha256: String,
}

/// One file per kind, plus three more of the `image` kind for the scenarios that need a file
/// nothing else is using: which kind covers a scenario does not matter to it, so `image` is the
/// cheapest and fastest of the five to prepare and ask.
struct Fixtures {
    image: Fixture,
    document: Fixture,
    video: Fixture,
    speech: Fixture,
    music: Fixture,
    race: Fixture,
    batch_a: Fixture,
    batch_b: Fixture,
}

impl Fixtures {
    fn build() -> Fixtures {
        let dir = std::env::temp_dir().join("mediacaption-end-to-end");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");

        let picture = |name: &str, color: &str| {
            make(&dir, name, &["-f", "lavfi", "-i", &format!("color=c={color}:s=64x64"), "-frames:v", "1"])
        };
        let tone = |name: &str, hz: u32| make(&dir, name, &["-f", "lavfi", "-i", &format!("sine=f={hz}:d=1")]);

        let image = picture("image.jpg", "blue");
        let document = picture("document.jpg", "white");
        let video = make(
            &dir,
            "video.mkv",
            &[
                "-f", "lavfi", "-i", "testsrc=d=2:s=320x240",
                "-f", "lavfi", "-i", "sine=d=2",
                "-c:v", "mpeg4", "-c:a", "libmp3lame", "-shortest",
            ],
        );
        let speech = tone("speech.mp3", 400);
        let music = tone("music.mp3", 600);
        let race = picture("race.jpg", "yellow");
        let batch_a = picture("batch_a.jpg", "cyan");
        let batch_b = picture("batch_b.jpg", "magenta");

        Fixtures {
            image: fixture("image", image),
            document: fixture("document", document),
            video: fixture("video", video),
            speech: fixture("speech", speech),
            music: fixture("music", music),
            race: fixture("image", race),
            batch_a: fixture("image", batch_a),
            batch_b: fixture("image", batch_b),
        }
    }

    fn one_of_each_kind(&self) -> [&Fixture; 5] {
        [&self.image, &self.document, &self.video, &self.speech, &self.music]
    }

    fn all(&self) -> [&Fixture; 8] {
        [
            &self.image, &self.document, &self.video, &self.speech, &self.music,
            &self.race, &self.batch_a, &self.batch_b,
        ]
    }

    fn forget_all(&self) {
        let mut conn = admin();
        for fx in self.all() {
            conn.tool("forget", json!({ "kind": fx.kind, "sha256": fx.sha256 }));
        }
    }
}

fn fixture(kind: &'static str, path: PathBuf) -> Fixture {
    let sha256 = sha256_of(&path);
    Fixture { kind, path, sha256 }
}

fn make(dir: &Path, name: &str, args: &[&str]) -> PathBuf {
    let out = dir.join(name);
    let mut all = vec!["-nostdin", "-hide_banner", "-loglevel", "error", "-y"];
    all.extend_from_slice(args);
    all.push(out.to_str().expect("a UTF-8 path"));
    let ran = Command::new("ffmpeg")
        .args(&all)
        .output()
        .expect("ffmpeg runs; install the ffmpeg package");
    assert!(
        ran.status.success(),
        "ffmpeg could not make {name}: {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    out
}

fn sha256_of(path: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum runs");
    assert!(out.status.success(), "sha256sum failed on {}", path.display());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("a hash")
        .to_owned()
}
