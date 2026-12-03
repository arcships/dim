# Session sources (issue #2511)

`session.sources` is the bounded read for a reopened Session's thread overview. It
returns committed user attachments and generated media without a client-side
history scan or persistent index. The Session timeline remains the only source of
truth.

## Contract

Request:

```json
{"sessionId":"...", "branchId":"...", "limit":50,
 "through":123, "after":"opaque-cursor"}
```

The server fixes `through` to the dispatched branch head for the first call. A
cursor is opaque and contains the fixed position and event position plus the
item-in-event offset. `limit` is 1..50. The server examines at most 512 committed
events per call and returns at most 50 items; a sparse page can return `next`.
Events after `through` are excluded. A cursor whose session, branch, or fixed
position differs is rejected. `done` is true only when no candidate remains.

Reply:

```json
{"sessionId":"...","branchId":"...","through":123,
 "items":[{"kind":"user_attachment","eventId":"...","sequence":12,
 "createdAt":"...","name":"notes.txt","mediaType":"text/plain",
 "size":12,"fileId":"...","read":{"method":"attachment.read",
 "sessionId":"...","fileId":"..."}}],
 "next":"..."}
```

Items may be `user_attachment` or `generated_media`; each has its originating
message/tool event and only a reference accepted by an existing byte reader.
Legacy text containing a hand-written Markdown path is never treated as an
attachment. File-backed text uses an explicit `Attachment` content block that
preserves the displayed text and durable Session file ID. Images use their
existing `ImageSource.fileId`. Generated media is included only when its
persisted result carries a provider-readable file reference; paths and opaque
blob IDs are not guessed.

## Ownership and compatibility

The App Server checks Session ownership through the existing SessionFiles reader;
no filesystem path is opened by this method. A method-unaware client keeps its
loaded-window history fallback. The endpoint is read-only and creates no
Timeline facts or index. A line that ends between selection and read is served
from the TimelineTree archive at its fixed head, as with `session.history`.

## Rule check

- §4.1–2: no new state is mutated; existing attachment ownership and tool-result
  producers own the facts and references.
- §4.3–5: pagination reads committed Timeline facts; no before callback or
  Timeline mechanism change.
- §4.6: this is a UI/source projection, not a context-input path.
- §4.7–8: the endpoint uses existing SessionFiles and TimelineTree contracts.
- §4.9: the list is derived UI data and does not add a Timeline event.
- ADR 002 D1–D5: Session-scoped RPC, no wiring plugin, language-neutral JSON;
  Rust structs are only its binding.

## Ablation review

A persistent source index, a client ledger, and Markdown-path inference were
considered and removed: they duplicate Timeline truth or misidentify user text.
A single endpoint is sufficient; separate attachment and media methods would
repeat cursor and ownership rules. Candidate and reply caps are required to
bound sparse pages and frame size.
