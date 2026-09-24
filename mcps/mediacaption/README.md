# mediacaption

An agent hands this backend media files by path, each with a kind, and gets a caption back: a
transcript for speech, a description for an image, a summary for a document. The daemon prepares
each file (scales, compresses, extracts), sends the prepared parts with the kind's prompt to a
multimodal model at a provider, and remembers the answer in SQLite, keyed on the file's hash and the
kind. A second request for the same file and kind costs nothing. A call can go to the synchronous
model now, or to the provider's batch API, which answers any time from minutes to a day later; the
client collects it with `lookup`.

The reason the backend exists: captions are small and media is large. A client that gets a caption,
or a promise of one, can delete the file, and everything it kept becomes searchable text.

This file is the specification. The code under `src/` implements it, and `tests/daemon.rs` proves
it; when the two disagree, fix whichever is wrong and say so here.

## 1. Shape

```
agent --stdio--> ncat -U ------------> mcp-mediacaption.sock ---------+
Cockpit page ---------------------------> mcp-mediacaption-admin.sock --+--> mediacaptiond
                                                                        |
   $XDG_CONFIG_HOME/mcp-mediacaption/settings.json   (kinds, providers, the two slots)
   $XDG_DATA_HOME/mcp-mediacaption/captions.sqlite   (one row per file and kind)
   $XDG_DATA_HOME/mcp-mediacaption/parts/<sha256>-<kind>/   (the prepared parts, 72 hours at most)
   keyring service=mcp-mediacaption account=<provider>     (the API key)
                                                                        |
                            ffmpeg / ffprobe / tesseract (prepare)      +--> https://<provider>
```

Files never cross the socket. A caller names a path on this machine, and the daemon reads it. The
daemon never deletes a file it did not create.

## 2. Words

| word | meaning |
|---|---|
| **item** | one file under one kind. Its key is `(kind, sha256)`. The same file under two kinds is two items, because the prompt differs. |
| **kind** | one of five, fixed in code: `speech`, `music`, `image`, `video`, `document`. Each is a preparation routine with **settings** a person can change and a **prompt** a person can rewrite. |
| **parts** | the files preparation makes from the original: a JPEG, an MP3, five frames. These are what the model sees. They live 72 hours at most. |
| **provider** | a server that speaks one **dialect** (`gemini` or `openai`) at one base URL, with one API key and a list of model names. |
| **slot** | `synchronous` or `batch`: which provider and model answer `caption`, and which answer `batch`. Each slot names one provider and one model. |
| **batch** | one submission to a provider's batch API, carrying many items. The provider answers within hours, or expires it: Gemini after 48 hours, OpenAI after 24. |
| **claim** | an in-memory mark that a call is working on an item or a batch right now. Held for one step of work, never across a call. |

## 3. Doors and tools

### `mediacaption` (the bare door)

What an agent gets. Sorted by what it does to the world: two tools read, two send a person's files
to a provider and spend money, one deletes.

| tool | hints | what |
|---|---|---|
| `list_kinds` | reads | The five kinds, each with what it takes, its settings, and its prompt. Call this first. |
| `lookup` | reads, networked | `items` of `kind`, `sha256`. The state of each item, with the caption when there is one. Answers from the table at once; a batch that is due for a poll is polled behind the answer, so the next `lookup` sees the result. Never prepares, never asks a model, never needs a file. |
| `inspect` | reads | `items` of `kind`, `sha256`. Everything recorded about each item: prompt, settings, parts, request, response, model version, times. See section 4. |
| `caption` | writes, networked | `kind` with `path`, `sha256`, or both. One item, now: from the table if it is there, else from the `synchronous` model. Blocks until the caption is there. |
| `batch` | writes, networked | `items` of `kind` with `path`, `sha256`, or both. Gets many items going through the `batch` model and the provider's batch API; each caption lands in the table whenever the provider answers, minutes to a day later. Hits come back with their captions. |
| `discard` | destroys | `items` of `kind`, `sha256`, and `drop_caption` (default false). Drops the parts now. With `drop_caption`, the row and its caption go too. |

The rule behind the arguments: a path lets the daemon start from the file; a hash addresses what
the daemon already holds. `caption` and `batch` take either or both. `lookup`, `inspect`, and
`discard` only ever address what is there, so they take hashes. A list may hold at most 1000 items,
because a request line is capped at 1 MiB by the lib, and a longer list is refused by name.

`caption` and `batch` carry the consent wording of section 10 in their descriptions; `discard`
carries the destroy wording.

### `mediacaption-admin`

What a person gets, through the Cockpit page or by hand. Nothing is on both doors: a door that held
the other's tools would be a superset, which AGENTS.md forbids. The page is built from these tools'
names and schemas and from the records the status card lists (section 9), so the names follow the
page's convention: `add_<record>`, `update_<record>`, and a verb per button.

| tool | hints | what |
|---|---|---|
| `update_kind` | writes | `kind` (enum of the five), then any of `prompt`, `long_edge`, `quality`, `channels`, `sample_rate`, `bitrate`, `frames`. Only the fields given change. A field the kind does not have is refused by name (section 5 says which kind has which). |
| `reset_kind` | writes | `kind`. Back to the shipped prompt and settings. |
| `add_provider` | writes | `provider` (the name), `dialect` (enum `gemini`, `openai`), `url` (the base URL; the page fills the dialect's default), `synchronous_models` and `batch_models` (lists of model names, one per slot, both optional: a provider is reachable without them, and a slot simply cannot name one whose list for that slot is empty), `key` (`"format": "password"`, optional). The key goes to the keyring, never into a file. |
| `update_provider` | writes | `provider`, then any of `url`, `synchronous_models`, `batch_models`, `key`. A model removed from a list empties the slot that named it - each slot is checked against its own list - and the reply says so. |
| `test_provider` | reads, networked | `provider`, `model`, `batch` (default false). Sends one short text request and reports the answer or the failure class. Waits 20 s at most. With `batch`, the model is taken from the batch list rather than the synchronous one, and the provider's batch API is asked for one listing afterwards: that spends nothing, and it is what says whether `batch` can use this provider at all. A provider that answers the chat path but has no batch API - OpenRouter today - passes the first half and fails the second, which is reported as a sentence rather than as a failure. |
| `remove_provider` | destroys | `provider`. Refuses while the provider has an open batch, naming the count and `collect`: the provider holds paid answers nobody could fetch afterwards. Otherwise removes it, clears its key from the keyring, and empties any slot that named it. |
| `update_slot` | writes | `slot` (enum `synchronous`, `batch`), `provider`, `model`. The model must be in that slot's own list on the provider: `synchronous_models` for `synchronous`, `batch_models` for `batch`. |
| `set_journal` | writes | `level` (enum `info`, `debug`, `trace`). How much the daemon writes to its journal (section 7); errors and warnings are always written. Stored with the settings, applied at once. |
| `collect` | writes, networked | Starts a poll of every open batch now, behind its answer, and answers with the counts of providers and batches. What the polls find lands on the status card, which the page watches. The page's "Check batches" button. |
| `list_work` | reads | Items by state: `batched`, `failed`, and the last `done`. For the page. Each also carries `asked`, `answered`, and `batch` when set, which a caption reply omits (section 4) but a person reading the page wants. |
| `forget` | destroys | `kind`, `sha256`. Deletes the row and its parts, so the next request does the work again. |

A provider's name is its id. It is matched case-insensitively on input and stored once, in the
spelling it was added with; that stored spelling is what the slots and the keyring account use, so a
caller who types `gemini` for a provider named `Gemini` reaches the same key. There is no rename;
remove and add again.

`kind` in every item schema is an `enum` of the five. The list is fixed in code, so a client's
cached `tools/list` never goes stale. The description still says to call `list_kinds` first, so a
model knows what each kind takes and what its prompt asks for.

A change to a kind's settings or prompt applies to items prepared or asked after it. A caption that
exists stays; `forget` the item, or `discard` it with `drop_caption`, to redo it.

Every tool that changes what the status card shows calls `mcp::changed(mcp::STATUS)` after it has
dropped its locks. That includes `caption`, `batch`, `discard`, `forget`, `collect`, and a poll
that collected something, because the card carries the item counts.

## 4. The calls on the bare door

### Naming an item

An item is a `kind` with a `path`, a `sha256`, or both:

```json
{"kind": "image", "path": "/home/me/Pictures/a.jpg"}
{"kind": "image", "path": "/home/me/Pictures/a.jpg", "sha256": "9f86..."}
{"kind": "image", "sha256": "9f86..."}
```

Every reply carries `sha256`, so a client never computes one: it learns the hash on the first call
and uses it afterwards. The one exception is a file that could not be read at all, which has no hash;
that item comes back `failed` at step `hash` with its `path` echoed, so the client can tell which
file it was. A `path` given in the request is echoed in the reply in every case.

Sending the hash with a path saves a read: the daemon looks the row up by the given hash first, and
a hit is answered without opening the file. The file is read and hashed only when the daemon has to
prepare it, and then the daemon's own hash is the one it uses, whatever the request said. A given
hash that is not the computed one is refused with both hashes named ("the file at ... hashes to ...,
not ..."): the client named the wrong file, or the file changed. So a hash the client sends is
trusted for a hit and checked whenever the file is read.

The hash is SHA-256 over the file's bytes, written as 64 lowercase hex digits, which is what
`sha256sum` prints. Nothing else goes into it: not the name, not the kind, not the size. A client
that wants to compute it ahead of time can, and the daemon's answer will match.

A path must be absolute and name a regular file the daemon can read. A relative path, a directory,
a FIFO or a device, or a file it cannot open is refused by name before anything is hashed. The
daemon runs as this user, so it reads what the user can read and nothing else. There is no URL
input: that would make the daemon a downloader and a holder of originals, and nothing needs it yet.

### `caption`: one item, now

```json
{"kind": "image", "path": "/home/me/Pictures/a.jpg"}
```

The reply is the item:

```json
{"kind": "image", "sha256": "9f86...", "path": "/home/me/Pictures/a.jpg", "state": "done",
 "needs_original": false, "caption": "...", "model": "Gemini/gemini-2.5-flash"}
```

The call blocks until the caption is there. A hit answers from the table. Anything else asks the
`synchronous` model and answers when it has replied: a new item, a failed one, and an item that is in a
batch, because `caption` means now and the caller chose it over `lookup`. An item in a batch gets
one check before the money is spent twice: unless its batch was polled in the last 60 s, `caption`
polls it in line, and a batch that has ended is collected and its caption reported, paid for once.
A batch still running, and a poll that fails, do not hold the call: `caption` asks the `synchronous` model,
and when the batch answer for that item arrives later, collection finds the row `done` and leaves
it. If another call is on the same item right now, this one waits for that step and then acts on
what it finds.

A `caption` call can come back `failed`, or `missing` for a hash alone with nothing behind it. It
comes back `batched` only when it has neither the file nor the parts to ask from. It never says
`working`.

### `batch`: get them going

```json
{"items": [{"kind": "image", "path": "/home/me/Pictures/a.jpg"},
           {"kind": "speech", "path": "/home/me/Recordings/call.m4a"},
           {"kind": "video", "sha256": "b94d..."}]}
```

The reply lists every item, in the order given, with its state and the counts:

```json
{"items": [
  {"kind": "image",  "sha256": "9f86...", "path": "/home/me/Pictures/a.jpg", "state": "done",
   "needs_original": false, "caption": "...", "model": "Gemini/gemini-2.5-flash"},
  {"kind": "speech", "sha256": "2c26...", "path": "/home/me/Recordings/call.m4a", "state": "batched",
   "needs_original": false, "since": "2026-08-23T14:02:11+02:00", "expires": "2026-08-26T14:02:09+02:00"},
  {"kind": "video",  "sha256": "b94d...", "state": "failed", "needs_original": true,
   "class": "rejected", "step": "prepare",
   "error": "ffmpeg: Invalid data found when processing input"}],
 "done": 1, "batched": 1, "missing": 0, "failed": 1}
```

The call looks every item up, prepares what is new, submits everything it holds in as few provider
batches as the size limit allows, and returns. It never waits for a model. It answers once, at the
end: a tool call has one reply, so hits cannot come back before the preparation of the rest; a
client that wants the hits first calls `lookup` first. While it runs it reports each item through
`notifications/progress` ("3 of 10: a.jpg, hit"), which a client may show and a model never sees.

An item given by hash alone is submitted when the daemon holds its parts (a failed item whose parts
have not expired), and comes back `missing` or `failed` with `needs_original: true` when it does
not. That is how a client runs a failed item again: the same call, with the hash that `lookup` gave
back. An item already in a batch is reported `batched` and not submitted again. A duplicate within
one call is answered twice with the same result, so the reply stays in step with the request.

Before it submits, a `batch` call also starts a poll, behind its own answer, of every open batch that
is due for one, so a client that only ever calls `batch` still sees its earlier batches collected on
the next `lookup`.

### `lookup`: what the daemon has

```json
{"items": [{"kind": "image", "sha256": "9f86..."},
           {"kind": "speech", "sha256": "2c26..."}]}
```

The reply has the same fields as `batch`'s. `lookup` reads the rows and reports them, at once, from
the table: a read is never gated on the network (AGENTS.md). What it does beyond reading is to start
a poll, behind its answer, of each batch among its items whose last poll is over 60 s old; that poll
stores what it finds, and the next `lookup` sees it. So a client collects batched captions by
calling `lookup` twice, a minute or more apart, which is what a client checking back tomorrow does
anyway. It never prepares, never asks a model, and never needs a file, so it is cheap to call often.

A client's loop is: `batch` the new files, delete them, `lookup` the hashes later until every one is
`done` or `failed`, then `batch` the failed ones again or `discard` them.

### `discard`: let go

```json
{"items": [{"kind": "video", "sha256": "b94d..."}], "drop_caption": false}
```

Drops the kept parts of each item now and answers each item as it then is. Without `drop_caption`,
a caption that is in the table stays, and one that is in flight in a batch still lands when the batch
ends; a `failed` row stays with `needs_original: true`. With `drop_caption`, the row goes too:
`lookup` then says `missing`, and a batch answer that arrives afterwards finds no row and is ignored.
The daemon cannot cancel one item inside a provider batch, so a discarded item still costs what the
provider charges for it.

### `inspect`: the record behind an item

A caption reply stays small: `caption` and `model`. Everything else the daemon knew when it did the
work is recorded on the row and comes back from `inspect`, per item:

| field | what |
|---|---|
| `prompt`, `settings` | the prompt text as sent, and the kind's settings as they were then |
| `parts` | what the model was given, one entry per part: name, bytes, and width and height, or duration, sample rate, channels, and bitrate |
| `provider`, `dialect`, `model` | as configured when the request was made |
| `model_version` | what the provider said it ran, from its answer (Gemini `modelVersion`, OpenAI `model`). A model name like `gemini-2.5-flash` can point at different weights over time; this is the answer to "which one, that day" |
| `request` | the exact request body, with each inline media part replaced by `{"part": "image.jpg"}`, so a record is kilobytes and not megabytes |
| `response` | the provider's exact answer as received, with its usage and token counts when it reports them. Fields the provider sent as `null` are left out, because nothing on this wire may be null |
| `asked`, `answered` | when the request went out and when the answer came back; for a batched item also `batch`, `submitted`, and `collected` |
| `hits`, `asks`, `failures` | the item's counters: how often a call found the caption here instead of asking, how often the item went to a model, how often it ended in `failed`. Section 8 says when each counts |

A failed item records the same for the attempt that failed. An item that was never sent has only what
exists. `inspect` reads the table and touches nothing else. An unknown hash answers `missing`.

### What a reply contains

Every item in a reply has `kind`, `sha256` (or `path` alone when the file could not be read),
`path` when the request gave one, `state`, and `needs_original`. The state adds:

| state | adds | meaning |
|---|---|---|
| `done` | `caption`, `model` | the caption is here. Every `done` carries it, whether it was a hit or the model was just asked. `model` is who wrote it, as `Provider/model` |
| `batched` | `since`, `expires`, and `problem` when the last poll of its batch failed | in a batch at the provider since `since`; not answered yet. `problem` names the class and the message of the failed poll, and the item stays in the batch |
| `missing` | nothing | the daemon has nothing for this hash; send the path |
| `working` | nothing | another call is preparing, asking, or submitting this item right now |
| `failed` | `class`, `step`, `error`, and `expires` while the parts exist | what went wrong (section 7), at which step, and what the provider or ffmpeg said |

`state` is one of those five words, and each tells the client what to do next:

| state | the client |
|---|---|
| `done` | reads the caption |
| `batched` | deletes the file if it has not, and calls `lookup` later |
| `missing` | finds the media and calls `caption` or `batch` with the path, or lets it go |
| `working` | calls `lookup` again in a moment. Only `lookup` says this, and `batch` for an item another `batch` call took over: a read never waits on work in flight (AGENTS.md), and a batch call does not wait on another's submit. `caption` and `batch` otherwise wait for the work and answer with its outcome |
| `failed` | reads `class` and `needs_original`, then calls `caption` or `batch` again: with the hash while the parts are kept (`expires` says until when), with the path otherwise; or `discard` |

`needs_original` is `false` when the daemon holds what it needs: the caption at `done`, the parts
otherwise, and `expires` says how long the parts stay. It is `false` at `done`, at `batched` while
the parts exist, and at `failed` while the parts exist. It is `true` for `missing` and `working`,
for a failure before the parts were complete (steps `hash` and `prepare`), and once the parts have
expired. The client deletes its file the moment it reads `false`.

### What takes time

A call does some of these steps, and its time is their sum:

| step | when | takes |
|---|---|---|
| read the table | always | milliseconds |
| hash the file | a path was given without a hash, or the item is new | milliseconds for a photo, seconds for a multi-GB video |
| prepare (ffmpeg) | the item is new, or failed before its parts were made, or its parts expired | under a second for a picture; tens of seconds for an hour of audio; 10 to 60 s for a video |
| ask the model | `caption` on an item with no caption yet | seconds for a picture, minutes for a long recording; at most 10 minutes per attempt, and at most three attempts (section 7) |
| submit a batch | `batch`, once per provider batch | the upload, then at most 30 s for the answer |
| poll a batch | `lookup`, `batch`, and `collect` start it behind their answer; `caption` on a batched item polls that batch in line first | at most 30 s, a little more when the batch ended and its results are fetched |
| wait for another call | `caption` or `batch` on an item another call is working on; `lookup` never waits | the rest of that one step |

Which steps each tool can take:

- `caption`: read; hash if needed; prepare if needed; on a batched item, poll its batch; ask the
  model if there is no caption; wait if
  held. A hit by hash is milliseconds, a hit by path is the hash, a miss is hash, prepare, and model.
- `batch`: read; hash each file; prepare each new item in turn; submit. It never asks a model and
  never waits for one. Seconds for a hundred photos; many minutes for fifty hour-long recordings,
  with a progress notification per item.
- `lookup`, `inspect`, `discard`: the table. Milliseconds, and never a wait on another call.

A client that gives up before a long call returns loses only its reply: the daemon finishes, stores
the result, and `lookup` gets it later. Claude Code moves a call that passes two minutes to the
background, and aborts one that has sent nothing for 30 minutes. A `batch` over many long recordings
can be silent that long when the client passed no progress token, because `notifications/progress`
goes out only to a client that asked for it; a client that wants the reply passes one. A cancelled
request stops between items, never inside a request to the model, and the answer to that request is
still stored.

A single-item call (`caption`) refuses a bad request as a whole (`isError`): an unknown kind, no
path and no hash, a path that is not an absolute regular file, a hash that does not match the file.
A list call (`batch`, `lookup`, `inspect`, `discard`) refuses only a malformed list; a bad item
inside it comes back `failed` with `class: rejected` and the step (`hash`, `prepare`), and the call
goes on with the others.

### What happens to one item

The row on disk has one of four states: `prepared`, `batched`, `done`, `failed`. A `prepared` row
carries a **reservation**: the id of the `batch` call that prepared it and means to submit it. The
row is `prepared` only after its parts directory is complete (written as `<id>.new`, then renamed).

A **claim** is in memory only: a key in a set behind a mutex with a condvar. It says a call is on
this item right now. It is held for one step of work and released when that step's result is
stored: hashing and preparing an item, asking the model for it (a `caption` call holds one claim
from the start of preparing through the model's answer, so nobody sees its row half-way), submitting
a set of items, or polling a batch. Never across a whole call. The release is a guard's `Drop`, so a
panic releases it too, and the condvar wakes every waiter. A daemon that dies mid-call leaves no
stale claim.

A call with a path first hashes the file and checks a hash that came with it. Then, for each item,
the call takes the claim on `(kind, sha256)`, reads the row, and acts on the table below.

| row | `caption` | `batch` | `lookup` |
|---|---|---|---|
| none, path given | prepare, insert `prepared`, ask the `synchronous` model, store `done`; report it | prepare, insert `prepared` reserved for this call, release; at the end of the call, claim every row still reserved for it in sorted order, submit them, store `batched`, release; report | (never has a path) |
| none, hash only | report `missing` | report `missing` | report `missing` |
| `failed`, no parts, path given | as none | as none | |
| `failed`, no parts, hash only | report `failed`, `needs_original: true` | the same | the same |
| `failed` with parts | ask the `synchronous` model from the parts; report | reserve for this call; submit at the end with the others | report it |
| `prepared`, reserved by a live `batch` call | take the reservation away; ask the `synchronous` model; report | reserve for this call instead (the earlier call skips it at submit and reports `working` for it) | report `working` |
| `prepared`, reservation dead (the call ended without submitting) | as `failed` with parts | as `failed` with parts | report it as `failed`, class `transient`, step `submit`, "the call that prepared it ended before sending" |
| claimed by another call | wait on the condvar, then read the row and act on this table again | the same | report `working` |
| `batched` | poll its batch in line unless a poll ran within 60 s, and report the caption when the batch has ended. Else ask the `synchronous` model from the parts, or from the file when the parts are gone and a path was given (the batch keeps running; its answer is skipped later because the row is `done`). With neither, report the row as it is, `needs_original: true` | report `batched`; poll behind the answer if due | report `batched`; poll behind the answer if due |
| `done` | report the caption | the same | the same |

The reservation is what keeps an item from being paid for twice without holding claims across a
call. A `caption` call that meets a reserved row takes the reservation and asks now; the `batch`
call that reserved it finds it gone at submit time and skips it. Two `batch` calls that both
prepared the same item cannot both submit it, because the submit step claims the row and re-reads
the reservation. A live reservation is one whose call id is in the daemon's set of running `batch`
calls; a reservation survives on disk past a crash or a cancel, and then reads as a stopped call.
A `batch` call that is cancelled between items marks its own reserved rows that way before it
stops, so nothing waits on a call that will not submit.

Three rules fall out of the claim:

- No call holds a claim while it waits for another, and the submit step claims its rows in sorted
  order, so no cycle of waiters can form.
- A waiter that wakes up reads the row again and acts on the table, rather than copying the other
  call's result. If the other call panicked, the row is unchanged and the waiter does the work
  itself. The wait is a `wait_timeout` loop that checks `ctx.cancelled()` each second, so a cancelled
  caller leaves.
- A batch id is claimed the same way while one call polls or collects it; a second poll of the same
  batch finds it claimed and does nothing, because the first will store the result.

Two clients that look the same hash up before either has called `batch` both get `missing`, both
fetch the media, and both call `batch`. The second costs one hash and one read: the claim serialises
them and the second sees `batched`. The second fetch is a waste the daemon cannot prevent, because
at lookup time it has never seen the item, and that is accepted.

### Batches

A `batch` call groups every item it holds into as few provider batches as the size limit allows
(Gemini: 20 MB of inline request, so an item near the 14 MB cap is a batch of its own; OpenAI: 200
MB of JSONL). One call can open several. The `batch` table keeps what collecting needs: the
provider, the model, the provider's batch id, and for OpenAI the output and error file ids once
known. The batch row and its items are written in one transaction right after the provider's reply.

A batch belongs to the provider it went to, not to the slot. The batch row records the provider,
the model, and the dialect at submission, and every poll and collect goes by the row: the provider
is looked up by name in the settings as they are now, for its URL and key, so a rotated key works
and a changed slot changes nothing for a batch already on its way. The caption that lands records
the batch's model. Only a new `caption` or `batch` reads the slots, at the moment it is called. A
provider with an open batch cannot be removed (section 3), so the name always resolves.

A poll asks a provider which of its batches have ended. It is one request per provider, not one per
batch: both batch APIs list every batch with its status (`GET /batches`, paged), and the daemon
reads pages until it has seen every open batch of its own, then fetches results only for the ones
that ended. Fifty open batches at one provider cost one request to find out which are done. While a
batch has not ended, nothing changes. A poll that fails (the network, a 5xx, a 401 after the key was
changed) is recorded on the batch row as its `problem`, and the items stay `batched`: the provider
is still working, and a failed question about a batch is not a failed batch. The reply for such an
item carries the `problem`, so a person sees a bad key on the status card and on the page, and the
next poll after the fix clears it. One answer ends a batch without a result: the provider does not
know it any more, because it is in none of the pages of the listing, or a direct `GET` of it answers
404, after a URL change or after the provider's retention ran out. Then every item of it becomes
`failed`, class `transient`, step `collect`, "the provider no longer knows this batch", and the
batch is closed, so `open_batches` can always reach zero.

When a batch has ended, collecting is one SQLite transaction. Every item with an answer becomes
`done`. Every item the provider reported an error for becomes `failed` at step `collect`, with that
error classified (section 7). Every item the provider did not answer at all becomes `failed`, class
`transient`, step `collect`, "the provider did not answer this item"; that covers an expired batch
and a result missing from a finished one. A result whose key has no row is ignored: the item was
forgotten meanwhile. A row that is already `done` is left as it is: a `caption` call answered it in
the meantime. A batch the provider refused as a whole, on a validation error, makes every item
`failed`, class `rejected`, step `submit`, with the provider's message. Then the batch row is
closed. The parts of the `done` items are deleted after the commit, and a directory that is already
gone counts as deleted.

Who polls: `caption` on a batched item polls that one batch in line, before it asks, unless a poll
ran in the last 60 s: one listing costs a second and can save paying for the item twice. A batch
another call is already polling means the answer is about to be stored, so `caption` releases its
claims, waits for that poll, and reads the row again; that is the one poll a caller waits for.
`lookup`, `batch`, and `collect`
start polls behind their answer, one thread per provider: `lookup` for the providers of the due
batches among its items, `batch` and `collect` for every provider with a due open batch (`collect`
for every provider with an open batch, due or not). `polled` is set to the submit time at
submission, so the 60 s rule holds from the start, and a batch is due when its last poll is over 60
s old. A poll claims the provider's open batches; one that finds them claimed by another poll does
nothing. A poll that collected something pushes the status card. No request waits for a poll.

Besides that, every request to the daemon, on either door, the page's read of the status card
included, looks at the open batches on its way in. One that was submitted over an hour ago and has
not been polled in the last hour is polled behind that request's answer. Most batches end within
their first hour, so a poll before that is mostly wasted, and one an hour after it costs one request
and keeps no finished batch waiting longer than an hour. So a batch whose submitter never came back
is still collected the next time anybody uses the daemon for anything. There is no timer in this:
both hours are thresholds on the batch row, compared when a request arrives, like the 60 seconds for
an item's own batch. A daemon nobody touches polls nothing, and loses nothing by it: the parts
expire on the next read, and a batch row is a few bytes.

### Closed loops

Nothing collects. Every path that creates parts has the path that deletes them, and the decision is
made when the parts are made, not by a sweep later.

| parts are deleted when | by |
|---|---|
| the item becomes `done` | the daemon, right after the commit |
| `discard` or `forget` names the item | the client or a person |
| 72 hours have passed since the parts were made, whatever the item's state | whoever reads the row next: `lookup`, `caption`, `batch`, `discard`, a poll that collects, `list_work`, the status count, or the start-up walk; `inspect` is the one reader that leaves the parts alone. `expires` on the row says when, and every reply with parts behind it carries it |
| a crash left a directory behind | once, at the next start and before the first connection is accepted: the daemon walks `parts/` and removes a `.new`, a directory with no row, and one whose row is `done` or past `expires`. Every `prepared` row then reads as a stopped call on its own, because reservations are live only in memory and no call survives a restart |

A `batched` item whose parts expire stays `batched`: the provider already has the parts. The 72
hours are chosen to outlive the longest a provider holds a batch (Gemini expires one after 48 hours)
plus the time between preparing and submitting, so a batch the provider expires still finds the
parts, and the item is `failed` with `needs_original: false`. A batch that outlives even that leaves
the item `failed` with `needs_original: true`, and the client sends the path again. A `failed`
item whose parts expire keeps its failure and says `needs_original: true`. A row whose parts
directory is gone while the row says otherwise reads as if the parts had expired.

A file that changes between hashing and preparing would give parts that do not match the hash. Size
and mtime are read before the hash and compared after preparation; a change is `rejected` at step
`prepare` with "the file changed while it was read".

## 5. Preparation

Everything goes through `ffmpeg`, `ffprobe`, and `tesseract`, spawned with `std::process::Command`
the way `mcp::secret` spawns `secret-tool`: arguments as a list, never a shell, stderr in the error
message. ffmpeg runs with `-nostdin -hide_banner -loglevel error -y`, because the daemon's stdin is
`/dev/null` and ffmpeg without `-nostdin` can stall on it. A missing binary is a `blocked` failure
at step `prepare` that names the package.

Before `image` and a picture-of-a-page `document` are scaled down, `tesseract <path> stdout` reads
the original, full-resolution file for any text on it. Shrinking a picture to `long_edge` can blur
small print past what the model can read from the copy it is actually given; the reading taken from
the original travels with it as a label, `Text found on the original, before scaling: ...`, sent to
the model right before the picture. A page with nothing tesseract can read carries no such label. A
PDF `document` skips this: it goes to the model unchanged, already carrying its own real text.

| kind | takes | parts | settings, with the shipped defaults |
|---|---|---|---|
| `image` | anything ffmpeg decodes as a picture; of an animation, the first frame | `image.jpg` | `long_edge` 512 px, `quality` 80 |
| `document` | a PDF, or a picture | a PDF is `document.pdf`, unchanged; a picture is `page.jpg` | `long_edge` 1024 px, `quality` 85, so text stays legible |
| `speech` | anything with an audio stream | `audio.mp3` | `channels` 1, `sample_rate` 16000 Hz, `bitrate` 32 kbit/s |
| `music` | anything with an audio stream | `audio.mp3` | `channels` 1, `sample_rate` 24000 Hz, `bitrate` 64 kbit/s. Gemini documents that it downsamples audio to 16 kbit/s and combines the channels into one whatever you send, so stereo at 96 kbit/s costs bytes and buys nothing. Raise it for a model that listens better |
| `video` | anything with a video stream that is a moving picture; an album cover attached to an MP3 (`attached_pic`) does not count | `frame-1.jpg` to `frame-N.jpg`, plus `audio.mp3` when there is an audio stream | `frames` 5, `long_edge` 640 px, `quality` 75, and for the audio `channels` 1, `sample_rate` 16000, `bitrate` 32 |

The settings and what the daemon accepts:

- `long_edge`, 64 to 8000: a ceiling; a picture is never upscaled.
- `quality`, 1 to 100, a person's scale where 100 is best. It is mapped to mjpeg's `-q:v`, where 2 is
  best and 31 is worst: `q = 2 + round((100 - quality) * 29 / 99)`. The mapping is stated because
  a value passed straight through would mean the opposite.
- `channels`, 1 or 2.
- `sample_rate`, one of the rates MP3 has: 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100,
  48000. An enum, not a range, because the encoder refuses anything else.
- `bitrate`, in kbit/s, one of MP3's table for the sample rate: 8 to 160 at 24000 Hz and below, 32
  to 320 above. The daemon lists the table in `list_kinds` and refuses a value off it.
- `frames`, 1 to 20.

The parts of one item must fit 14 MB together, which is 19 MB after base64, under Gemini's 20 MB per
inline request. The frames count toward it. The audio bitrate is lowered to fit: the largest table
value not above `(14 MB - the frames) * 8 / duration`, down to a floor of 16 kbit/s for speech and
32 kbit/s for music. At the floor, speech fits about two hours; a recording longer than that is
`rejected` at step `prepare` with the duration and the limit named, and so is a PDF over 14 MB, a
document that is neither PDF nor picture, and a file ffmpeg cannot decode.

Video frames are taken at `(i + 0.5) / frames` of the duration, so none is at the very end, where a
seek writes nothing. The duration comes from `ffprobe`; a stream that reports none (a WebM written
by a live source) is decoded once to count its frames. A clip shorter than one second is one frame.
Each frame is introduced to the model as `Frame 1 of 5 at 0:12`, and the audio as `The audio track`.
For `image`, ffmpeg is told `-frames:v 1`, so an animated GIF or WebP gives its first frame instead
of an error.

MP3 is the one audio format both dialects list: OpenAI takes wav and mp3, Gemini takes mp3 among
others. The model gets the parts first and the prompt last (the vision guidance: picture, then text).

The default prompts ship in code, next to the settings, and `reset_kind` brings a kind back to them.
They are written for a search index, because that is what the captions are for: small text that
stands in for a large file.

Each ends with the same two rules, which are about the shape of the answer rather than the media.
**The caption is a record, not a conversation**: a model told only what to describe will, given
something it cannot describe, address the person and ask them to send another file - "Please upload
your image so I can assist you!" is a real caption a real model wrote here, for a picture it had
been given. **And a file the prompt does not fit still gets described**: told what to do with a
blank page, a flat colour, a test pattern, silence or a single tone, the model writes down what it
actually received instead of insisting nothing arrived. Both failures are cheap to meet and
expensive to keep, because a caption is stored and served from then on.

- **image**: "Describe this image for a search index. Write three short paragraphs. 1: what is in
  the picture: the subject, the setting, the people by role rather than name, the objects, and the
  time of day if you can tell. 2: the mood and the style: the light, the colours, and whether it is a
  photo, a drawing, a screenshot, or a diagram. 3: every piece of text in the image, word for word,
  in reading order, and its language. End with one line of five to ten keywords. You are writing a
  record, not talking to anyone: never address a reader and never ask for another file. If the
  picture is blank, one flat colour, a test pattern, too dark to make out, or otherwise not
  something the above fits, say so in one sentence and describe exactly what you did receive."
- **document**: "Summarise this document for a search index. Say what it is (a letter, an invoice, a
  contract, an article, a form), who it is from and to, and what it is about. List every date,
  amount, reference number, and name in it. Then give a one-paragraph summary in the document's own
  language. End with one line of five to ten keywords. You are writing a record, not talking to
  anyone: never address a reader and never ask for another file. If the page is blank, unreadable,
  or carries no document at all, say so in one sentence and describe exactly what you did
  receive."
- **speech**: "Transcribe the speech word for word, in its own language. Start a new line when the
  speaker changes, and label the speakers Speaker 1, Speaker 2, and so on when you can tell them
  apart. Write [inaudible] for what you cannot make out, and leave filler sounds out. After the
  transcript, add one line with the language, the number of speakers, and the setting (a call, a
  lecture, a conversation) as far as you can tell. You are writing a record, not talking to anyone:
  never address a reader and never ask for another file. If there is no speech - silence, a tone,
  noise, or music alone - say so in one sentence and describe what you did hear."
- **music**: "Describe this music so a person can find it again: the genre and subgenre, the tempo,
  the mood, the instruments, whether there are vocals and in which language, and the lyrics you can
  make out. Name the artist or the song only if you are sure, and say unknown otherwise. End with one
  line of five to ten keywords. You are writing a record, not talking to anyone: never address a
  reader and never ask for another file. If this is not music - silence, a single tone, a test
  signal, noise, or speech alone - say so in one sentence and describe what you did hear."
- **video**: "You get frames taken at equal intervals, in order, and the audio track. Describe the
  video for a search index: what happens, in order; who appears, by role rather than name; where it
  is; what is said, as a transcript if it is short and as a summary if it is long; and any text on
  screen, word for word. End with one line of five to ten keywords. You are writing a record, not
  talking to anyone: never address a reader and never ask for another file. If the frames are
  blank, a test pattern, or otherwise carry no scene, and if the audio is silence or a tone, say so
  in one sentence and describe exactly what you did receive."

## 6. Providers and dialects

A provider is a base URL and a dialect. The dialect appends its own paths to the base URL's path
(`base.path` without its trailing slash, then the dialect's path; never `Url::join`, which would
drop `/v1beta`). Defaults the page offers:

| dialect | base URL | key header |
|---|---|---|
| `gemini` | `https://generativelanguage.googleapis.com/v1beta` | `x-goog-api-key: <key>` |
| `openai` | `https://api.openai.com/v1` | `Authorization: Bearer <key>` |

### A refusal is not a caption

A model that will not describe a file has to be told apart from one that did, because a caption is
stored and served from then on: kept as a caption, a refusal becomes that file's permanent record,
is answered as a hit ever after, and counts as a successful ask. It is a `rejected` failure
instead, with the parts kept, so the same file can be tried against another model by hash alone.

Three things are looked for, and the first two need nothing of the model:

- the `openai` dialect's own signals - `finish_reason: content_filter`, or a `refusal` on the
  message;
- the `gemini` dialect's - a `promptFeedback.blockReason`, or a `finishReason` that is not `STOP`
  or `MAX_TOKENS`;
- the token `CANNOT_DESCRIBE:`, which every prompt tells the model to answer with, and its reason,
  when it will not describe a file at all.

The third exists because the first two are often absent. A refusal on policy usually arrives as
`finish_reason: stop` and ordinary prose - "I can't fulfill this request, as this image depicts
explicit adult content that violates safety and content policies" is one this daemon really
received, in a 200 with nothing else in it to go on. **Matching prose is not the answer**: refusals
are worded a thousand ways, a caption that merely reads like one would be thrown away, and text put
in a file on purpose could make a model produce one. A token the prompt asks for is a thing the
daemon defined, and it is all that is matched.

A provider without a key sends no key header. That is what a local server (llama.cpp, Ollama) wants,
and it is what the tests use. A provider that needed one answers 401, which is `blocked`. The status
card says `key: false` for a provider with no key, and `keyring: <reason>` when the keyring could not
be asked, never `false` for a keyring that did not answer.

Every request is a fresh `net::http::Client` with a fresh connection: a caption request takes seconds,
a handshake takes milliseconds, and a connection that is never reused is never retried by `net`, so
a request that costs money is sent once. An `ask` waits up to 10 minutes for the answer, because a
long recording takes the model a while. A poll, a collect, and a submit wait 30 s for the answer
after the body is sent. `test_provider` waits 20 s, under the Cockpit page's own 30 s limit per
request, so a stuck provider shows on the page as a failure instead of a hang.

### `gemini`

- Ask: `POST /models/{model}:generateContent`, body `{"contents": [{"parts": [{"inlineData":
  {"mimeType": "image/jpeg", "data": "<base64>"}}, ..., {"text": "<prompt>"}]}]}`. The caption is
  `candidates[0].content.parts[].text` joined; `modelVersion` is the model version.
- Submit: `POST /models/{model}:batchGenerateContent`, body `{"batch": {"display_name": "...",
  "input_config": {"requests": {"requests": [{"request": {...}, "metadata": {"key": "<kind>/<sha256>"}}]}}}}`.
  The reply is a long-running operation; its `name` (`batches/...`) is the batch id.
- Poll: `GET /batches` lists them, paged; `GET /{name}` reads one. The operation contract decides: `done: false` means still running;
  `done: true` with `response` means ended; `done: true` with `error` means the provider refused or
  failed the whole batch. `metadata.state` is read for the word only (`BATCH_STATE_*` on REST;
  `JOB_STATE_*` in the SDKs; the daemon accepts either prefix and never depends on it).
- Collect: `response.inlinedResponses.inlinedResponses[]`, one entry per request, each with a
  `response` or an `error`, matched by the request's key. An entry with neither, or a missing entry,
  is "the provider did not answer this item".
- Inline input is limited to 20 MB per batch and 9.5 h of audio per request.

### `openai`

- Ask: `POST /chat/completions`, body `{"model": ..., "messages": [{"role": "user", "content": [
  {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,..."}},
  {"type": "input_audio", "input_audio": {"data": "<base64>", "format": "mp3"}},
  {"type": "file", "file": {"filename": "document.pdf", "file_data": "data:application/pdf;base64,..."}},
  {"type": "text", "text": "<prompt>"}]}], "max_completion_tokens": 16000}`. The caption is
  `choices[0].message.content`; `model` in the answer is the model version. A `finish_reason` of
  `length` means the answer was cut short, and a cut answer is not a caption: the item is `failed`,
  class `rejected`, "the answer was cut at 16000 tokens". `max_completion_tokens`, not `max_tokens`,
  because the o-series models refuse the old name.
- Submit: `POST /files` (multipart, `purpose=batch`) with one JSONL line per item
  `{"custom_id": "<kind>/<sha256>", "method": "POST", "url": "/v1/chat/completions", "body": {...}}`;
  then `POST /batches` with `{"input_file_id", "endpoint": "/v1/chat/completions",
  "completion_window": "24h"}`. The reply's `id` is the batch id.
- Poll: `GET /batches` lists them, 100 per page, newest first; `GET /batches/{id}` reads one. `status` is `validating`, `in_progress`, `finalizing`, `cancelling`
  (still running), `completed`, `expired`, `cancelled` (ended), or `failed` (the whole batch
  refused; its `errors` carry the reason). A status not in that list is treated as still running and
  recorded as the batch's `problem`, naming the word.
- Collect: `GET /files/{output_file_id}/content` when `output_file_id` is present, one JSONL line
  per answered item, matched by `custom_id`; `GET /files/{error_file_id}/content` when that id is
  present. An expired batch still has answers in its output file, and they are charged for, so they
  are collected; the items without one are "the provider did not answer this item". A file id that is
  absent is not an error, it means that file has nothing in it.
- A batch holds at most 50,000 requests or 200 MB.

Audio through `openai` needs an audio-capable model (`gpt-4o-audio-preview` and its successors); a
text-only model answers 400, which lands as `rejected` with the provider's own words.

The exact field names are re-checked against the provider documentation while implementing:
`https://ai.google.dev/api/batch-mode` (the REST reference, not the guide),
`https://ai.google.dev/gemini-api/docs/batch-api`, and
`https://developers.openai.com/api/docs/guides/batch`. The test fakes answer in the shapes the
reference gives, not in shapes the spec remembers.

## 7. When something fails

The daemon classifies every failure into one of three classes and tells the client. The client
decides what to do next; the daemon keeps the parts for 72 hours so that a second try is cheap.

| class | meaning | examples |
|---|---|---|
| `transient` | try again soon | connection refused, TLS error, a failure while sending or waiting, HTTP 408, 429, 500-504, 529; a batch the provider expired; an item the provider did not answer |
| `blocked` | a person must act | 401, 402, 403, 404 (no such model); keyring locked; no model chosen for the slot; ffmpeg or tesseract missing |
| `rejected` | this item, with this model, will not work | 400, 413; a refusal (see below); the model answered nothing; an answer cut short; ffmpeg cannot decode the file; a part over the size cap; a wrong hash |

A failed row records the `step` (`hash`, `prepare`, `ask`, `submit`, `collect`), the class, and the
provider's message. Whatever the class, the parts stay until their 72 hours run out, because a
`rejected` that arrives at collect time may come after the client deleted the original on our
`needs_original: false`, and deleting the parts then would destroy the only copy. A second try with
the hash runs again from the failed step without preparing again; a second try with the path starts
over. A client that knows it will not retry calls `discard`.

Retries inside a call: a `transient` failure is tried up to three times with waits of 2 s and 8 s,
but only when the failure came before the request body was written (resolve, connect, TLS), or as a
429 or 5xx answer that arrived within 30 s. A failure while sending the body, a timeout waiting for
the answer, and a 5xx that took minutes to arrive are reported at once: the provider may already
have the request, and a 10-minute wait repeated three times would hold the caller for half an hour.
`net::http` says which of the two a failure was.

### The journal

Much of this daemon works where no reply can carry the story: polls behind answers, waits on
claims, retries between attempts. The journal is the record a person searches when one of those
went wrong. The daemon writes one line per event to stderr, systemd files it, and
`journalctl --user -u mcp-mediacaption` reads it back.

- A line is a short verb and then `key=value` pairs: `ask provider=Gemini kind=image
  sha256=9f86... ms=2140`. It carries the ids it has (`call`, `kind`, `sha256`, `batch`,
  `provider`, `step`), and the hash is written in full, so the hash in a reply finds every line of
  that item's story.
- Each line starts with the `<N>` priority prefix from sd-daemon(3). journald files it under that
  priority and `journalctl -p` filters by it, so no crate, no log file, and no rotation is needed:
  the journal already does storage, timestamps, and search.
- `error` and `warning` are always written; a poll or collect that fails in the background writes a
  `warning` naming the batch, because nobody reads its reply. The `journal` setting gates the rest.
  `info`, the default, is a call's start and end, every state change of an item and a batch, and
  every submit, poll, and collect with its counts. `debug` adds the claims taken, released, and
  waited for, the reservations taken and stolen, and the retry and poll decisions, the skips
  included. `trace` adds request URLs with their durations and the ffmpeg command lines.
- Never in the journal, at any level: a key, a caption, a prompt, a request or response body, or
  the bytes of a file. The row records those for `inspect`. The journal says what happened, never
  what the data was.

A panic in a tool is a failed call, as everywhere in this repo. A poisoned lock stops the daemon.

## 8. Storage

### Settings: `$XDG_CONFIG_HOME/mcp-mediacaption/settings.json` (0600, via `mcp::store`)

```json
{"kinds": {"image": {"long_edge": 1280, "prompt": "Describe this image ..."},
           "music": {"bitrate": 96}},
 "providers": [{"provider": "Gemini", "dialect": "gemini",
                "url": "https://generativelanguage.googleapis.com/v1beta",
                "synchronous_models": ["gemini-2.5-flash", "gemini-2.5-pro"],
                "batch_models": ["gemini-2.5-flash"]}],
 "slots": {"synchronous": {"provider": "Gemini", "model": "gemini-2.5-flash"},
           "batch":     {"provider": "Gemini", "model": "gemini-2.5-flash"}},
 "journal": "debug"}
```

`kinds` holds only what a person changed; every other field is the shipped default, so a new
default in a later release reaches everybody who did not override it, and `reset_kind` is "remove
the entry". A missing `journal` means `info`.

A provider keeps two model lists, because `caption` and `batch` are different endpoints and often
take different models: `synchronous_models` and `batch_models`. A slot may only name a model from its
own list, and an empty `batch_models` is how a provider with no batch API at all - OpenRouter today
- says so, which is what stops the `batch` slot being pointed at it. A file from before the split
carries one `models`, and it becomes both lists, so nothing set up earlier stops working. A file
from before the slot was renamed carries `immediate_models` and a slot named `immediate`; both are
read under the new spelling, and the file is written back in the new spelling at the next change.

**With no file at all, a fresh install is already set up, bar the keys.** Three providers are
seeded - OpenRouter, OpenAI, and Gemini - each with its base URL, its dialect, and its models, and
both slots are pointed at a pair that works: `synchronous` at OpenRouter's `xiaomi/mimo-v2.5`, `batch`
at Gemini's `gemini-3.7-flash`. OpenRouter's `batch_models` is empty because it has no batch API, so
the `batch` slot will not offer it. The one thing missing is a key, which is the one thing this
daemon will not invent.

The model names do go stale, since a provider retires a model every few months, and a retired one
becomes a name that fails when it is asked; `update_provider` with the name that replaced it is the
cure, and it is the same cure whether the name was shipped here or typed by a person. Nothing is
written until a person changes something, so the seeded settings stand again on each start until
then; after that the file carries them, and a provider removed stays removed. A file whose
`providers` is an empty list is a person's own doing and is left alone.

Validation on read follows `mcps/imap/src/accounts.rs`, with one difference. A file that does not
parse, or a provider with a required field missing, is an error naming the path, never an empty
default. A kind field that is out of range, a journal level that is not one of the three, or a slot
that names a provider or model that is gone,
is a `problem` on the status card, and the default (or no slot) is used in the meantime, so that
`update_kind`, `reset_kind`, and `update_slot` can repair it. The tools meant to fix a setting must
not be the ones a bad setting stops.

### Table: `$XDG_DATA_HOME/mcp-mediacaption/captions.sqlite`

```sql
CREATE TABLE item (
  kind     TEXT NOT NULL,
  sha256   TEXT NOT NULL,
  name     TEXT NOT NULL,            -- the original file name, for the page
  state    TEXT NOT NULL,            -- prepared | batched | done | failed
  reserved TEXT,                     -- while prepared: the id of the batch call that means to submit it
  batch    TEXT,                     -- batch.id while batched, kept through failed
  expires  TEXT,                     -- while the parts exist: when they were made + 72 h
  model    TEXT,                     -- "Provider/model" that answered
  caption  TEXT,
  step     TEXT, class TEXT, error TEXT,   -- when failed
  -- what inspect returns, written when the request is made and when the answer arrives
  prompt   TEXT, settings TEXT, parts TEXT,          -- settings and parts as JSON
  provider TEXT, dialect TEXT, model_version TEXT,
  request  TEXT, response TEXT,                      -- JSON, media replaced by {"part": name}
  asked    TEXT, answered TEXT,
  -- what happened to this item, kept through a re-prepare, gone with the row
  hits     INTEGER NOT NULL DEFAULT 0,   -- a call found the caption here instead of asking
  asks     INTEGER NOT NULL DEFAULT 0,   -- sent to a model, in line or in a batch
  failures INTEGER NOT NULL DEFAULT 0,   -- ended in `failed`, at any step
  created  TEXT NOT NULL, updated TEXT NOT NULL,
  PRIMARY KEY (kind, sha256));

CREATE TABLE batch (
  id        TEXT PRIMARY KEY,        -- the provider's id
  provider  TEXT NOT NULL, model TEXT NOT NULL, dialect TEXT NOT NULL,
  submitted TEXT NOT NULL, polled TEXT NOT NULL, closed TEXT,
  problem   TEXT,                    -- the last failed poll: class and message, cleared by a poll that works
  extra     TEXT);                   -- dialect notes, such as OpenAI's file ids
```

Three counters ride on each row and say what happened to the item. `hits` counts the calls that
found the caption in the table instead of asking for it: a `caption` or `batch` call on a done row,
a `lookup` of one, and a `caption` call whose in-line poll collected it. A fresh answer is not a hit,
and neither is anything a person reads: `inspect` and `list_work` leave the counters alone. `asks`
counts the times the item went to a model, once per interactive ask and once per batch submission.
`failures` counts the times the row went to `failed`, at whichever step. A re-prepare keeps the
counters, `forget` and a `discard` with `drop_caption` take them with the row, and a hit moves only
`hits`, so `updated` still says when the caption last changed. The status card sums the three over
every row as `totals`.

The file carries a `user_version`, and `UPGRADES` in `db.rs` holds one step per version, so a table
made by an earlier daemon reaches the current shape in one transaction the first time the daemon
opens it. A fresh file gets `SCHEMA` at once and runs no step. A file from a later daemon is refused,
naming both versions, because this build cannot know what its rows need.

Times in the table are UTC in `Stamp::iso()` form, which sorts as text; every time on the wire is
the local wall clock with its offset through `tz::format`, as everywhere in this repo.

One `rusqlite::Connection` in `static DB: Mutex<Option<Connection>>`, opened on first use with a
`Result` (the `mcps/imap/src/accounts.rs` shape for `ACCOUNTS`; a `LazyLock` would panic on a
failed open and stay poisoned), with `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`.
The claim set is a `Mutex<Vec<Key>>` beside a `Condvar`, because `HashSet::new` is not `const`. The
UI never reads this file; it asks the daemon.

The caption is data, not cache: once the client deletes its original, this table is the only copy of
both the caption and, for 72 hours, the prepared parts. That is why both live under
`$XDG_DATA_HOME`.

### Parts: `$XDG_DATA_HOME/mcp-mediacaption/parts/<sha256>-<kind>/`

Written as `<id>.new/` and renamed, so a directory that exists is complete. Preparation removes a
`.new` left by a crash before it starts. Deleted by the rules of "Closed loops".

### Keyring

`service=mcp-mediacaption`, `account=<provider name as stored>`. `add_provider` and
`update_provider` write it, `remove_provider` clears it, nothing reads one back.

## 9. The Cockpit page

`ui/mediacaption/main.ts` is one line, `page("mediacaption", "Media captions")`, as the Mail page is
today. `page()` builds a status card, one panel per kind of record the status lists, and a card per
remaining tool, all from the schemas. So the page is decided by the status card and the tool names:

- The status card lists `providers` (each with `provider`, `dialect`, `url`, `synchronous_models`,
  `batch_models`, and `key: true|false` or `keyring: <reason>`), `kinds` (each with `kind`, its settings, its prompt, and
  `changed`, the names of the fields that differ from the default), and `slots`, always the two of
  them, each with `slot` and, once a person has pointed it somewhere, `provider` and `model`, plus
  `items` with counts per state, `totals` (`hits`, `asks`, `failures`, summed
  over every row), `open_batches`, `journal` (the level
  in force), `problem` when the
  settings have a fault, and `ffmpeg` and `tesseract` (each checked at each read; a `which` is
  cheap). All of it comes from the settings and one SQLite count; nothing on the card touches the
  network.
- A record's fields carry the names the update tool takes (`url`, `models`, `long_edge`, ...), so
  the form for a picked record starts from what the card reports, with no table in between. This is
  the Mail page's rule (`Account::describe` in `mcps/imap/src/accounts.rs`), and `key` follows its
  `password`: the record says whether one is stored, and the form's password box always starts
  empty.
- `providers` gets a panel with New (`add_provider`), the form for a picked one (`update_provider`),
  and a Remove button. `kinds` gets a panel with the form (`update_kind`) and a Reset button.
  `slots` gets a panel with the form (`update_slot`) and a Test button: `test_provider` needs a
  provider *and* a model, which is what that panel already has picked, so it has no panel of its
  own and the page lists it in `own` to keep a second way in off the page.
- `collect`, `list_work`, and `forget` go under the heading "Work" (`Tool::grouped("Work")`).
- `set_journal` goes under the heading "Logging", and its own description says what the levels mean
  and where the journal is read, so that card needs nothing above it.
- "Work" opens with a paragraph the page passes as `notes`, because what those tools are *for* is
  about the group and no one tool can carry it: batches collect themselves behind later calls, so
  in normal use there is nothing to press there at all, and nothing under that heading captions
  anything or spends money.
- The foot of the page lists what each door serves, as every page here does.

Two small things in `ui/libs`: `form.ts` gains a `format: "multiline"` branch that renders a
`<textarea>`, which the prompt field declares, and `style.css` gains the one rule for it. Both are
general, not this page's.

A person's "Check batches" is `collect`, which answers at once with the count and lets the results
arrive on the status card, so a slow provider never runs into the page's 30 s per request.
A person's Retry is `batch` with the hash from `list_work`, on the bare door, which is not on this
page; the Work card says so. A person who wants it on the page gets it when a second page needs it.

## 10. What leaves this machine, and who says yes

`caption` and `batch` send the prepared parts of a person's files to a provider on the internet, and
they cost money. The daemon asks nobody: it serves the agent that called, and the agent's client is
where a person approves a tool call. So the rule rides in the tool's description, as the consent
rule does in `mcps/imap`, and in the same form: one `leaves_machine!` macro at the top of `main.rs`
that holds the wording once: "The prepared parts of each file leave this machine for the chosen
provider, and every request costs money. Before you call this, tell the person which files and
which provider, and wait for a yes. One yes covers the files it named and nothing after them." The
bare door's instructions say the same.

`discard`, `forget`, and `remove_provider` destroy something, and AGENTS.md wants a tool that
destroys to say so. One `ask_first!` macro holds that wording: "This cannot be undone. Say what you
are about to remove and wait for a yes." For `discard` with `drop_caption` it is the only copy of
the caption; for `forget` too; for `remove_provider` it is the key and the slots.

The daemon sends nothing until a person has added a provider and chosen it in a slot, from the admin
door or the page.

## 11. What this needs from the rest of the repo

The backend is a literal and a function, and where it needs more, the lib is what changes
(AGENTS.md). "Changes outside the backend", under Implementation below, names each change exactly:
`net::http`, `net::hash`, `mcp::journal`, `mcp::testing`, `ui/libs/form.ts`, and AGENTS.md itself.

---

# Implementation

The specification above is the contract. What follows is the plan for building it: where the code
goes, what the rest of the repo must provide first, the order of work, and the tests that prove
each part. When the code and this part disagree, the code was wrong or this part was; fix the one
that is and say so here.

## Files

```
mcps/mediacaption/
  Cargo.toml                 package mediacaption, bin mediacaptiond, features modern = ["mcp/modern"],
                             deps mcp, net, serde_json, rusqlite (bundled)
  deploy/mcp-mediacaption.service   as mcps/imap/deploy/mcp-imap.service, with
                             EnvironmentFile=-%h/.config/mcp-mediacaption/env and Environment=RUST_BACKTRACE=1
  deploy/env.example         "there is normally nothing to put here"
  README.md                  this file
  src/main.rs                DOORS, the two tool tables, the two consent macros, impl Mcp (NAME, status,
                             instructions), main: the start-up walk, then mcp::run
  src/settings.rs            Kind settings, Provider, Slot; load/save via mcp::store; the defaults; validation
                             with problems; the cached copy behind mcp::lock (pattern: mcps/imap/src/accounts.rs)
  src/db.rs                  open(), the two tables, every query the flow needs; one Connection behind a Mutex;
                             the expiry check on every read of a row
  src/prepare.rs             the five kinds: each one's settings struct with its defaults and ranges, its default
                             prompt, the ffprobe/ffmpeg commands, the size rule, the parts directory
  src/gemini.rs              ask, submit, poll, collect for the gemini dialect
  src/openai.rs              the same for openai, plus the multipart upload and the JSONL
  src/dialect.rs             the Dialect enum, the key header, the request/response shared by both,
                             Failure { class, step, message } and the classifier
  src/work.rs                the flow of section 4: claims + condvar, reservations, the per-row table, the
                             call id set, batching by size, polling (one listing per provider, behind the answer)
  src/admin.rs               the admin tool handlers
  tests/daemon.rs            see Verification
  tests/fake.rs              a plain-HTTP provider on 127.0.0.1 that speaks both dialects from canned answers
                             in the shapes the REST references give
ui/mediacaption/
  manifest.json (order 45), index.html (copy of ui/hello/index.html with its own title), main.ts (one line)
```

Every tool is `Tool::new(name, description, schema_fn, call)` with `.titled()` and `.doing()`, as in
`mcps/hello/src/main.rs`. Arguments come through `ctx.str`, `ctx.opt_str`, `ctx.args`. Results are
`json!({...}).into()` with `.returning()` for the item-list tools. A field with no value is left out
of every reply, never sent as `null`; the harness refuses a null anywhere in a message
(`mcps/libs/src/testing.rs`, `well_formed`).

## Changes outside the backend

1. **`net/src/http.rs`**: `Client::bare(url: &Url) -> Client`, a client with no
   `Authorization` line (`auth` becomes an `Option`, and the `serves` refusal no longer speaks of
   credentials), so a dialect adds its own key header; `Client::patient(self, read: Duration) ->
   Client`, the read timeout to use when it dials (`net::tls` gains `connect_for(host, port,
   timeout)` and `connect_tls_for`, and the existing `connect` calls them with `TIMEOUT`). The error
   of `request` becomes a small struct, `Failure { sent: bool, message: String }`, so a caller can
   tell a failure before the body was written from one after; `Display` keeps today's text, and the
   two callers that match on a string keep working. The `User-Agent` becomes `mcp-rust`; it was
   `mcp-caldav` for every caller, and the module comment stops saying CalDAV only. Multipart is a
   string body with a `Content-Type: multipart/form-data; boundary=...` header, so `request`'s
   `Option<&str>` body is enough; JSONL and base64 are ASCII.
2. **`net/src/hash.rs`**: `pub fn sha256(read: impl Read, stop: impl Fn() -> bool) -> Result<String,
   String>` over `ring::digest::Context`, hex out, checking `stop` between 1 MiB blocks so a
   cancelled call leaves a multi-GB file. `ring` becomes a direct dependency of `net`; it is already
   built for `rustls`, so this adds no crate. It sits in `net` because `ring` does, and `net`'s
   comment says so.
3. **`mcps/libs/src/testing.rs`**: `Conn` sets a 60 s read timeout on its socket, so a
   deadlock in a backend fails the test naming the request that got no reply instead of hanging the
   suite under the `Alone` mutex. `Daemon` pipes the child's stderr to a file in its private
   runtime directory: `Daemon::stderr()` reads it for test 14, and a test that fails still prints
   it, so a backtrace reaches the person as it does today.
4. **`mcps/libs/src/journal.rs`** (new): the journal writer of section 7. The level sits in an
   `AtomicU8` behind `journal::set`, and `error!`, `warn!`, `info!`, `debug!`, and `trace!` write
   one `<N>`-prefixed line to stderr; a gated level costs one atomic load and formats nothing. It
   is in the lib because every backend has the same journal.
5. **`ui/libs/form.ts`** and **`style.css`**: the `multiline` branch and its rule.
6. **`AGENTS.md`**: a Layout bullet for `mcps/mediacaption/`; under Dependencies, one paragraph for
   `rusqlite` (bundled SQLite; the table is the product, it needs queries by state and by batch, and
   a JSON file rewritten on every caption is not that) and one sentence for `ring` named directly.
   `cargo tree -e normal -i syn` must stay empty; `bundled` needs a C compiler, which the repo
   already needs for `ring`. Re-measure the "binaries" row under "Measured, not guessed": the SQLite
   amalgamation makes this daemon bigger.

## Order of work

1. `net`: `hash.rs`, `Client::bare`, `patient`, `Failure`, the user agent. Unit tests for the hash
   vectors. `mcps/libs`: `journal.rs`; `testing.rs`: the read timeout and the stderr file.
2. `settings.rs` + `db.rs` + `main.rs` with the admin tools and status, no network. Tests 1-5.
3. `prepare.rs`. Test 9.
4. `dialect.rs`, `gemini.rs`, `openai.rs`, `work.rs`, the bare-door tools, `collect`. `tests/fake.rs`.
   Tests 6-8, 10-14.
5. `ui/mediacaption/`, the `form.ts` branch.
6. `AGENTS.md`, this file where building taught something, `cargo xtask install mediacaption`,
   `cargo xtask verify`.

## Verification

`cargo test --workspace` and `cargo test --workspace --features modern`. The tests drive the real
`mediacaptiond` over a real socket through `mcp::testing::Daemon`, with `XDG_CONFIG_HOME` and
`XDG_DATA_HOME` both pointed at a scratch directory before the first spawn (the imap harness sets
only the first; without the second the suite would write into the real `~/.local/share`) and the
serialising `Alone` harness from `mcps/imap/tests/daemon.rs`. No test calls a tool with a `key`:
that writes the real login keyring. The provider is `tests/fake.rs`: a `TcpListener` on
`127.0.0.1` answering HTTP/1.1 in the REST shapes, reading each whole body by `Content-Length`
before it answers, answering with `Content-Length`, recording every request, and able to hold an
answer for a set time or to hang. Media comes from ffmpeg itself (`-f lavfi -i color=c=red:s=64x64
-frames:v 1`, `-f lavfi -i sine=d=2`, `testsrc` with `sine` for a video), so the tests need ffmpeg,
and fail naming the package when it is missing. `image` and `document` also run `tesseract`, so
those need it installed too; a plain colour test picture carries no text, so it answers with
nothing to read rather than a failure. Where a test needs time to have passed (`expires`,
`polled`), it writes the table directly rather than sleeping; where one needs the ten-minute ask
wait to end, it sets `MEDIACAPTION_ASK_TIMEOUT_MS` for the daemon it spawns. That override exists
for the tests and for nothing else.

1. `--doors` lists `mcp-mediacaption` and `mcp-mediacaption-admin`, and binds nothing.
2. The bare door has exactly `list_kinds`, `lookup`, `inspect`, `caption`, `batch`, `discard`; no
   tool is on both doors.
3. The status card answers on a fresh install and with no network, showing the three seeded
   providers with their models and both slots pointed, and reports `ffmpeg` and `tesseract`; with the fake
   hung, `lookup` and the status card still answer within a second, and so does `lookup` on an
   item a `caption` call is asking the fake about.
4. Kinds: `list_kinds` shows the five with their defaults and the bitrate table; `update_kind`
   changes `image`'s `long_edge` and the status card marks it as changed; `update_kind` with
   `frames` on `image` is refused naming the field; a `long_edge` of 10 and a `sample_rate` of 20000
   are refused naming the range or the table; `reset_kind` brings the default back; a settings file
   written by the test with `quality: 101` gives a `problem` on the card and a daemon that still
   answers `update_kind`; `caption` with an unknown kind is refused naming the five.
5. Providers: `add_provider` with models; `update_slot` fills a slot and the card shows it;
   `update_slot` with a model not on the list is refused; `update_provider` that drops the chosen
   model empties the slot and says so; `remove_provider` with an open batch is refused naming
   `collect`; `remove_provider` otherwise empties the slot and leaves the seeded three; a name typed
   in another case reaches the same provider. Each slot takes a model from its own list: the batch
   slot refuses an synchronous-only model and the other way round, dropping a model from one list
   empties only that slot, and a provider with an empty `batch_models` cannot be named by the batch
   slot at all. Two admin calls at once, on their own connections, both
   survive: one reading before the other wrote used to overwrite it.
6. `caption`, `image`, against the fake `openai`: the request carried one `image_url` data URL of
   `image/jpeg`, the prompt last, and `max_completion_tokens`; the reply is `done` with the caption,
   the path echoed, and a `sha256` equal to `sha256sum` of the file; the parts directory is gone; a
   second call for the same file reaches the fake zero times; `lookup` with that hash answers the
   same caption; a call with the path and a wrong `sha256` is refused naming both hashes; `lookup`
   with an unknown hash answers `missing`; an animated GIF under `image` is `done`; the fake answers
   with `finish_reason: length` and the item is `failed`, `rejected`, "cut"; `forget` makes the next
   call reach the fake again.
7. `batch`, `speech`, against the fake `gemini`: `batchGenerateContent` received the items with
   `metadata.key`; the reply is `batched` with `expires`; `lookup` at once polls zero times; the
   test sets `polled` back an hour, the fake lists the batch as running, `lookup` answers `batched`
   at once and the fake sees one `GET /batches` listing shortly after, and one only, for two open
   batches at that provider; the fake then lists it as ended and serves `done: true` with
   `response.inlinedResponses.inlinedResponses[]` in the REST shape, with one item missing; after
   the next `lookup` pair the answered items are `done` and the missing one is `failed`,
   `transient`, `collect`; `collect` on the admin door answers at once with the counts and the
   second batch is collected behind it, seen on the status card; a batch the fake stops listing is
   closed with its items `failed`, `transient`, `collect`; an unrelated `list_kinds` call, with a
   batch submitted two hours ago (the test writes the table) and not polled for an hour, makes the
   fake see one listing behind it. `caption` on a batched item whose batch the fake lists as ended
   answers the batch's caption, and the fake's `generateContent` endpoint is reached zero times; on
   a batch the fake lists as running, `caption` asks the `synchronous` model, answers `done`, and the batch
   stays open; a batch polled within the last 60 s is not polled again: `caption` asks at once and
   the fake sees no listing.
8. Failures: the fake refuses the connection twice then answers, and `caption` returns `done`; the
   fake holds its answer past the daemon's limit (set short for the test), and the call returns
   `failed`, `transient`, with the fake reached once; the fake answers 401, the call returns
   `failed` with `class: blocked`, `step: ask`, `needs_original: false`, `expires`, and the parts
   are still there; the test deletes the original, fixes the fake, calls `batch` with the hash
   alone, gets `batched`, and then `done` from `lookup` once the fake ends the batch. That is the
   client's whole reason to delete early. A poll that gets 503 leaves the items `batched` with a
   `problem` and the batch row's `problem` set; the next working poll clears it; a poll that gets
   404 closes the batch and fails its items `transient` at `collect`; a `caption` on a batched item
   whose in-line poll gets 503 still asks the `synchronous` model and answers `done`. `discard` on a
   failed item removes its parts and the row then says `needs_original: true`; `batch` with the hash
   alone then answers `failed` with `needs_original: true` rather than submitting; `discard` with
   `drop_caption` on a `done` item makes `lookup` say `missing`. A row whose `expires` is set into
   the past loses its parts on the next `lookup`, which answers `failed` with `needs_original:
   true`.
9. Preparation: a 2 s video with sound yields five frames under 640 px and an `audio.mp3`, with the
   frame instants inside the clip; a 0.2 s clip yields one frame; an MP3 with a cover picture under
   `video` is `rejected`, "no moving picture"; a picture under `document` yields `page.jpg` at most
   1024 px with `-q:v` mapped from 85; a text file under `image` is `rejected` at step `prepare`;
   `quality` 1 and 100 give `-q:v` 31 and 2.
10. Three connections at once on the same new item: `caption` with the path, `batch` with the
    path, and `lookup` with the hash. The fake holds its answer for 500 ms. The fake is reached
    once; `caption` and `batch` answer `done` with the same caption, and `lookup`, which never
    waits, answers `missing`, `working`, or `done` depending on when it read the row, and never
    anything else. A second case: `batch` prepares an item and, before it submits (the fake holds
    the submit), `caption` takes the reservation and asks the fake; the batch then submits nothing
    for it, and the item is `done`, not `batched`. A third case: `caption` on a batched item while
    another call's poll of that batch is fetching the results (the fake holds them); `caption`
    waits, answers the batch's caption, and the `synchronous` endpoint is reached zero times. `Conn`'s read
    timeout turns a deadlock into a named failure.
11. `forget` on a claimed item waits and then removes it; `forget` on a `done` item removes the
    row, and the next `caption` reaches the fake again.
12. Closed loops: the fake answers 400, the item is `failed` with `class: rejected`,
    `needs_original: false`, and the parts are still there; a later `batch` call for another item
    starts a poll of an older open batch that is past its interval; a `parts/<id>` left beside a
    `done` row, a `parts/<id>.new`, and a `prepared` row with a dead reservation are handled at the
    daemon's next start before it answers its first request.
13. `inspect` on a `done` item returns the prompt that was sent, the settings, one `parts` entry
    with the JPEG's width and height, the request with the image replaced by `{"part":
    "image.jpg"}` and no base64 anywhere, the fake's response with its `null` fields left out, the
    `model_version` the fake put in it, and `asked` before `answered`; on a failed item it returns
    the failed attempt; on an unknown hash it answers `missing`.
14. The journal: at the default level, a `caption` call writes its start and the change to
    `done`, and no claim line; after `set_journal` to `debug` the same flow writes the claim
    lines, and the status card shows the level; back at `info` they stop; the level survives a
    restart of the daemon. At `trace`, the whole journal of a `caption` run contains neither the
    caption text, nor the prompt, nor any base64 of the parts.
15. A refusal is a failure and never a caption: the `CANNOT_DESCRIBE:` token and an `openai`
    `content_filter` each become `rejected` at step `ask` carrying the reason, with no caption in
    the reply and none stored for `lookup` to serve as a hit later, and the parts kept; the
    `gemini` dialect does the same for a `promptFeedback.blockReason` and for a `finishReason` of
    `SAFETY`.
16. A model slower than the caller: with `wait: 1` against a fake that holds its answer for three
    seconds, `caption` answers `working` with the hash inside the second, the ask is not cancelled,
    and `lookup` has the caption when it lands, with the model asked once. `wait: 0` waits for it.

Then: `cargo xtask install mediacaption`, open the Cockpit page, paste a key into one of the three
seeded providers - the slots already name one - and
`echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"caption","arguments":{"kind":"image","path":"/home/.../photo.jpg"}}}' | ncat -U $XDG_RUNTIME_DIR/mcp-mediacaption.sock`.
`cargo xtask verify mediacaption` checks both clients connect and list the tools.

## Assumptions stated

- A provider with no key is allowed, for local servers and for the tests.
- The 72-hour life of the parts, the 14 MB cap on one item's parts, the 60 s poll interval, the
  16000-token answer limit, and the 1000-item list cap are code constants. The per-kind sizes and
  rates are settings.
- `caption` takes one item. A client that wants several at once opens several calls; the daemon
  allows 64 in flight.
- Large audio items make Gemini batches of one item each (20 MB inline cap), so fifty recordings are
  fifty batches to poll. Gemini's Files API would put them in one; it is not in the first version.
- Anthropic's dialect is a later addition behind the same enum; the first version ships two.
