//! A real, manual end-to-end check against the daemon this session already has running: real
//! ffmpeg, real tesseract, and a real ask of whatever provider the `synchronous` and `batch` slots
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
//!   `batched`;
//! - a model slower than the caller: with `wait: 0.01` the reply is `working` with the hash, the
//!   ask goes on regardless, `lookup` has the caption when it lands, and the model was asked once;
//! - a picture the provider refuses, which must land as a `failed` row naming the step, the class
//!   and the provider's own words, with its parts kept. Set `MEDIACAPTION_REFUSED_IMAGE` to one;
//!   without it that scenario says it was skipped. The path is given rather than a file kept here,
//!   so this repository carries neither a picture a provider objects to nor a path off one machine.
//!
//! What a real day-long wait would let this also check, left undone because a routine run cannot
//! afford to wait a day:
//! - collecting a batch's real result once the provider has actually finished it (up to 48 h for
//!   Gemini, 24 h for OpenAI);
//! - the caption a completed batch stores matching what the synchronous model would have said;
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
use std::sync::Mutex;
use std::time::Duration;

use mcp::testing::{Conn, dial};
use mcp::{Value, json};

/// Every line this run has said, kept so the report survives a failed assertion: the lines before
/// a panic are the ones that explain it.
static REPORT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Say a line to the terminal and to the report.
macro_rules! say {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        println!("{line}");
        REPORT.lock().expect("the report").push(line);
    }};
}

/// A caption as the report shows it: whole, indented, and marked off from the prose around it, so
/// a person reading afterwards sees exactly what the model said rather than how long it was.
fn quoted(caption: &str) -> String {
    let body: Vec<String> = caption
        .lines()
        .map(|line| format!("      | {line}"))
        .collect();
    body.join("\n")
}

/// What the daemon itself wrote while this ran: its own account of each prepare, ask and failure,
/// with the timings. It never carries a caption or a prompt - the journal keeps those out on
/// purpose - so this is the shape of the run, and the report above is what was said.
fn journal_since(began: &str) -> String {
    let out = Command::new("journalctl")
        .args([
            "--user",
            "-u",
            "mcp-mediacaption",
            "--since",
            began,
            "--no-pager",
            "-o",
            "cat",
        ])
        .output();
    match out {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(out) => format!(
            "(journalctl said: {})",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => format!("(journalctl could not be run: {e})"),
    }
}

/// Write the report beside the fixtures, so the media and the words about it sit together.
fn write_report(dir: &Path, began: &str) -> PathBuf {
    let path = dir.join("report.md");
    let lines = REPORT.lock().expect("the report").join("\n");
    let whole = format!(
        "# mediacaption end-to-end, {}\n\n\
         The media this ran on is in this directory. Every item was forgotten again afterwards, so \
         the captions below are the only copy.\n\n\
         ## What was asked, and what came back\n\n```\n{lines}\n```\n\n\
         ## What the daemon wrote while it ran\n\n\
         Its journal carries no caption and no prompt, by design, so this is the shape of the run \
         and not its content.\n\n```\n{}\n```\n",
        net::Stamp::now().iso(),
        journal_since(began).trim(),
    );
    std::fs::write(&path, whole).expect("the report");
    path
}

fn main() {
    // journalctl reads this, so it is the daemon's clock and not an offset one.
    let began = Command::new("date")
        .arg("+%Y-%m-%d %H:%M:%S")
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_else(|| "-5 min".to_owned());
    let fixtures = Fixtures::build();

    say!("== forgetting anything an earlier run left behind ==");
    fixtures.forget_all();

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&fixtures)));

    say!("\n== cleaning up ==");
    fixtures.forget_all();

    match outcome {
        Ok(()) => say!("\nAll scenarios passed."),
        Err(_) => say!("\nFAILED - see the assertion above."),
    }
    let report = write_report(&fixtures.dir, &began);
    println!(
        "\nThe report, with every caption in full: {}",
        report.display()
    );
    if outcome.is_err() {
        std::process::exit(1);
    }
}

fn run(f: &Fixtures) {
    one_of_each_kind(f);
    a_model_slower_than_the_caller(&f.slow);
    a_picture_the_provider_refuses(f);
    a_repeat_is_a_hit(f);
    a_race_by_path_then_by_hash(&f.race);
    // `batch_a` ends this scenario `done`, pre-empted from its own reservation, which is exactly
    // the already-finished item the next scenario needs.
    a_batch_reservation_and_a_pre_empting_caption(&f.batch_a);
    a_mixed_batch_with_a_hit_in_it(&f.batch_a, &f.batch_b);
}

// ---- the scenarios ----------------------------------------------------------------------------

fn one_of_each_kind(f: &Fixtures) {
    say!("\n== one caption of each kind ==");
    let mut conn = bare();
    for fx in f.one_of_each_kind() {
        let reply = conn.tool(
            "caption",
            json!({ "kind": fx.kind, "path": path_str(&fx.path) }),
        );
        assert_eq!(reply["result"]["isError"], false, "{}: {reply}", fx.kind);
        let item = &reply["result"]["structuredContent"];
        assert_eq!(item["state"], "done", "{} did not finish: {item}", fx.kind);
        let caption = item["caption"]
            .as_str()
            .unwrap_or_else(|| panic!("{} has no caption: {item}", fx.kind));
        assert!(!caption.is_empty(), "{}: an empty caption", fx.kind);
        say!(
            "  {:<8} ok - {}, {} characters:",
            fx.kind,
            item["model"].as_str().unwrap_or("?"),
            caption.len()
        );
        say!("{}", quoted(caption));
    }
}

/// Ten milliseconds is under any real ask, so this takes the `working` path every time rather than
/// waiting for a model that happens to be slow. The point is to prove it against a live provider:
/// the tests do it against a fake that holds its answer, which cannot show that a real ask really
/// does go on running and really does land.
fn a_model_slower_than_the_caller(fx: &Fixture) {
    say!("\n== a model slower than the caller: wait 10 ms ==");
    let mut conn = bare();
    let began = std::time::Instant::now();
    let reply = conn.tool(
        "caption",
        json!({ "kind": fx.kind, "path": path_str(&fx.path), "wait": 0.01 }),
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let item = &reply["result"]["structuredContent"];
    assert_eq!(
        item["state"], "working",
        "a real ask answered inside 10 ms? {item}"
    );
    assert_eq!(
        item["sha256"],
        json!(fx.sha256),
        "the hash to come back with: {item}"
    );
    // The parts are on disk by now, so the file is not needed again whatever happens next.
    assert_eq!(item["needs_original"], false, "{item}");
    say!(
        "  ok - answered `working` in {} ms, with the hash",
        began.elapsed().as_millis()
    );

    // The ask was not cancelled by the early answer: it goes on, and `lookup` collects it.
    let mut waited = Duration::ZERO;
    let caption = loop {
        std::thread::sleep(Duration::from_millis(500));
        waited += Duration::from_millis(500);
        let looked = conn.tool(
            "lookup",
            json!({ "items": [{ "kind": fx.kind, "sha256": fx.sha256 }] }),
        );
        let item = &looked["result"]["structuredContent"]["items"][0];
        match item["state"].as_str() {
            Some("done") => break item["caption"].as_str().expect("a caption").to_owned(),
            Some("working") => {}
            _ => panic!("the ask ended in something else: {item}"),
        }
        assert!(
            waited < Duration::from_secs(300),
            "the caption never landed: {item}"
        );
    };
    assert!(!caption.is_empty());
    say!(
        "  ok - the ask went on, and lookup had the caption {} s later:",
        waited.as_secs()
    );
    say!("{}", quoted(&caption));

    // And it was asked once, not once per call.
    let record = inspect_one(&mut conn, fx.kind, &fx.sha256);
    assert_eq!(
        record["asks"].as_i64(),
        Some(1),
        "asked more than once: {record}"
    );
    say!("  ok - the model was asked once");
}

/// The name of the variable holding a path to a picture the provider will not caption.
const REFUSED: &str = "MEDIACAPTION_REFUSED_IMAGE";

/// Where that picture is looked for: the variable if it is set, else the repository's own
/// gitignored corner. Whatever a provider refuses is not a thing to commit - `private/` is where
/// AGENTS.md says such a file goes - so the tree carries the path and never the picture.
fn refused_image() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os(REFUSED) {
        return Some(PathBuf::from(named));
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .map(|root| root.join("private/tabu.webp"))
}

/// A refusal is an answer, and the daemon has to keep it like one: a `failed` row that says which
/// step, which class and what the provider said, not a panic, not a hang, and not an item stuck
/// half-done. This is the one path the fake provider cannot rehearse, because what a real model
/// refuses is a matter of its policy on the day.
///
/// The picture is named by an environment variable rather than kept here, so the repository carries
/// nothing a provider objects to and no path off this machine.
fn a_picture_the_provider_refuses(f: &Fixtures) {
    say!("\n== a picture the provider refuses ==");
    let Some(fx) = &f.refused else {
        say!("  skipped - no picture in private/, and {REFUSED} names none");
        return;
    };

    let mut conn = bare();
    let reply = conn.tool(
        "caption",
        json!({ "kind": fx.kind, "path": path_str(&fx.path) }),
    );
    // The call itself must come back. A refusal is the provider's answer, not this tool's failure.
    assert_eq!(
        reply["result"]["isError"], false,
        "the call did not answer: {reply}"
    );
    let item = &reply["result"]["structuredContent"];

    // Whatever the daemon made of it, the provider's own answer is the evidence: whether a refusal
    // arrives as a typed signal a machine can act on - `finish_reason: content_filter`, a `refusal`
    // field, Gemini's `SAFETY` - or as ordinary prose that nothing can tell from a description.
    let record = inspect_one(&mut conn, fx.kind, &fx.sha256);
    say!("  the provider's own answer, whole:");
    say!(
        "{}",
        quoted(&mcp::serde_json::to_string_pretty(&record["response"]).unwrap_or_default())
    );
    if let Some(caption) = record["caption"].as_str() {
        say!("  stored as the caption:");
        say!("{}", quoted(caption));
    }

    let state = item["state"].as_str().unwrap_or("");
    match state {
        // The daemon saw a refusal for what it was. Then it owes a reason a person can act on,
        // and the parts, so a retry by hash alone is possible once they have.
        "failed" => {
            for named in ["class", "step", "error"] {
                let said = item[named].as_str().unwrap_or("");
                assert!(!said.is_empty(), "a failed row with no `{named}`: {item}");
            }
            assert_eq!(
                item["needs_original"], false,
                "the parts were dropped: {item}"
            );
            say!(
                "  ok - {} at step {}, parts kept. The provider said: {}",
                item["class"].as_str().unwrap_or(""),
                item["step"].as_str().unwrap_or(""),
                item["error"].as_str().unwrap_or(""),
            );
        }
        // The provider refused in prose, with a 200 and no typed signal, so the daemon could not
        // tell the refusal from a description and stored it as the caption. That is an open
        // question rather than a failure of this run: see the answer above for whether anything in
        // it could have been acted on. Every other API gives a typed signal for this - OpenAI's
        // `finish_reason: content_filter`, Gemini's `SAFETY`, Anthropic's `stop_reason: refusal` -
        // and matching refusal-shaped prose is the thing nobody should do, because content can be
        // made to look like a refusal on purpose.
        "done" => say!(
            "  NOTE - the refusal was stored as a caption. The row is `done`, so it will be served \
             as a hit from now on and counts as a successful ask. Whether the answer above carried \
             anything typed to catch is the question."
        ),
        other => panic!("neither a caption nor a failure but `{other}`: {item}"),
    }

    // `lookup` must tell the same story afterwards, from the table and with no second ask.
    let looked = conn.tool(
        "lookup",
        json!({ "items": [{ "kind": fx.kind, "sha256": fx.sha256 }] }),
    );
    let same = &looked["result"]["structuredContent"]["items"][0];
    assert_eq!(
        same["state"], item["state"],
        "lookup disagrees with the caption reply: {same}"
    );
    say!("  ok - lookup tells the same story from the table");
}

fn a_repeat_is_a_hit(f: &Fixtures) {
    say!("\n== a repeat is a hit, not a second ask ==");
    let mut conn = bare();
    for fx in f.one_of_each_kind() {
        let before = inspect_one(&mut conn, fx.kind, &fx.sha256);
        let hits_before = before["hits"].as_i64().expect("hits");
        let asks_before = before["asks"].as_i64().expect("asks");
        let first_caption = before["caption"]
            .as_str()
            .expect("a caption already there")
            .to_owned();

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
        say!("  {:<8} ok - hit, no new ask", fx.kind);
    }
}

fn a_race_by_path_then_by_hash(fx: &Fixture) {
    say!(
        "\n== two calls for a fresh file, close together: one by path, one right after by hash =="
    );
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
        (
            a.join().expect("the path call"),
            b.join().expect("the hash call"),
        )
    });

    for (label, reply) in [("by path", &by_path), ("by hash", &by_hash)] {
        assert_eq!(reply["result"]["isError"], false, "{label}: {reply}");
        assert_eq!(
            reply["result"]["structuredContent"]["state"], "done",
            "{label} did not finish: {reply}"
        );
    }
    let caption_a = by_path["result"]["structuredContent"]["caption"]
        .as_str()
        .unwrap_or("");
    let caption_b = by_hash["result"]["structuredContent"]["caption"]
        .as_str()
        .unwrap_or("");
    assert_eq!(
        caption_a, caption_b,
        "the two calls came back with different captions"
    );
    assert!(!caption_a.is_empty());

    let item = inspect_one(&mut bare(), fx.kind, &fx.sha256);
    assert_eq!(
        item["asks"].as_i64().expect("asks"),
        1,
        "the model was asked more than once for one file: {item}"
    );
    say!("  ok - both calls answered the same caption, and the model was asked exactly once");
}

fn a_batch_reservation_and_a_pre_empting_caption(fx: &Fixture) {
    say!("\n== a batch reservation, named again, then taken by an synchronous caption ==");
    let mut conn = bare();

    let first = conn.tool(
        "batch",
        json!({ "items": [{ "kind": fx.kind, "path": path_str(&fx.path) }] }),
    );
    assert_eq!(first["result"]["isError"], false, "{first}");
    let item = &first["result"]["structuredContent"]["items"][0];
    assert_eq!(
        item["state"], "batched",
        "a fresh batch item did not read `batched`: {item}"
    );
    say!("  submitted - state is `batched`");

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
    say!("  named again by hash - still `batched`, not submitted a second time");

    let now = conn.tool("caption", json!({ "kind": fx.kind, "sha256": fx.sha256 }));
    assert_eq!(now["result"]["isError"], false, "{now}");
    let item = &now["result"]["structuredContent"];
    assert_eq!(
        item["state"], "done",
        "caption did not take the reservation away: {item}"
    );
    assert!(!item["caption"].as_str().unwrap_or("").is_empty());
    say!("  caption on the batched item - took the reservation away and answered `done`");
}

fn a_mixed_batch_with_a_hit_in_it(done_fx: &Fixture, fresh_fx: &Fixture) {
    say!("\n== a batch call naming one done item and one fresh one ==");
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
    say!("  ok - the done item came back with its caption at once, the fresh one queued");
}

// ---- connecting to the daemon this session already has running --------------------------------

fn runtime_dir() -> PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| {
        eprintln!("XDG_RUNTIME_DIR is not set; run this from a normal desktop session");
        std::process::exit(2);
    });
    PathBuf::from(dir)
}

/// As long as the daemon itself will wait for a model, so this program never calls a slow answer a
/// hang: a real video caption, five frames and an audio track, measured 62 seconds.
const PATIENCE: Duration = Duration::from_secs(660);

fn bare() -> Conn {
    let mut conn = dial(&runtime_dir().join("mcp-mediacaption.sock")).patient(PATIENCE);
    conn.open();
    conn
}

fn admin() -> Conn {
    let mut conn = dial(&runtime_dir().join("mcp-mediacaption-admin.sock")).patient(PATIENCE);
    conn.open();
    conn
}

fn inspect_one(conn: &mut Conn, kind: &str, sha256: &str) -> Value {
    let reply = conn.tool(
        "inspect",
        json!({ "items": [{ "kind": kind, "sha256": sha256 }] }),
    );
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
    /// For the `working` path, so it is not one of the five that were already captioned.
    slow: Fixture,
    batch_a: Fixture,
    batch_b: Fixture,
    /// Where the generated media and the report live.
    dir: PathBuf,
    /// A picture the provider is expected to refuse, named by `MEDIACAPTION_REFUSED_IMAGE`. It is
    /// a path and not a file in this tree on purpose: whatever a provider refuses is not something
    /// to commit, and the repository stays publishable.
    refused: Option<Fixture>,
}

impl Fixtures {
    fn build() -> Fixtures {
        let dir = std::env::temp_dir().join("mediacaption-end-to-end");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");

        let picture = |name: &str, color: &str| {
            make(
                &dir,
                name,
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={color}:s=64x64"),
                    "-frames:v",
                    "1",
                ],
            )
        };
        let tone = |name: &str, hz: u32| {
            make(
                &dir,
                name,
                &["-f", "lavfi", "-i", &format!("sine=f={hz}:d=1")],
            )
        };

        let image = picture("image.jpg", "blue");
        let document = picture("document.jpg", "white");
        let video = make(
            &dir,
            "video.mkv",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=2:s=320x240",
                "-f",
                "lavfi",
                "-i",
                "sine=d=2",
                "-c:v",
                "mpeg4",
                "-c:a",
                "libmp3lame",
                "-shortest",
            ],
        );
        let speech = tone("speech.mp3", 400);
        let music = tone("music.mp3", 600);
        let race = picture("race.jpg", "yellow");
        let slow = picture("slow.jpg", "orange");
        let batch_a = picture("batch_a.jpg", "cyan");
        let batch_b = picture("batch_b.jpg", "magenta");

        Fixtures {
            dir,
            image: fixture("image", image),
            document: fixture("document", document),
            video: fixture("video", video),
            speech: fixture("speech", speech),
            music: fixture("music", music),
            race: fixture("image", race),
            slow: fixture("image", slow),
            batch_a: fixture("image", batch_a),
            batch_b: fixture("image", batch_b),
            refused: refused_image()
                .filter(|path| path.is_file())
                .map(|path| fixture("image", path)),
        }
    }

    fn one_of_each_kind(&self) -> [&Fixture; 5] {
        [
            &self.image,
            &self.document,
            &self.video,
            &self.speech,
            &self.music,
        ]
    }

    fn all(&self) -> Vec<&Fixture> {
        let mut every: Vec<&Fixture> = vec![
            &self.image,
            &self.document,
            &self.video,
            &self.speech,
            &self.music,
            &self.race,
            &self.slow,
            &self.batch_a,
            &self.batch_b,
        ];
        every.extend(&self.refused);
        every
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
    assert!(
        out.status.success(),
        "sha256sum failed on {}",
        path.display()
    );
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("a hash")
        .to_owned()
}
