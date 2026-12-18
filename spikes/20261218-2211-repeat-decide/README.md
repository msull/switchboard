Question: On the unmodified remote port, what do two identical, two different, and two repeated park/close/resume ticket commands get when posted back to back, with the first still in flight?
Answer: Every one is dispatched to the runner twice (two `DispatchCall`s each); two different decides in flight both get the first call's 200, because replies are matched on ticket and decision id only.

# Repeat ticket commands on the remote port

`experiment.rs` is appended to `tests/remote.rs` for one run (`run.sh`, from the repo root; it refuses a `tests/remote.rs` with uncommitted changes and restores the file from its own copy on any exit). It pairs a `control` device, then posts through the real TLS listener:

- Inline fake (`blocks: false`, the reply on the same pass): two identical decides one after the other, then two different ones.
- Blocking fake (`blocks: true`, the Dispatch port on its own thread, as the real socket): two requests posted before the app serves either, so the first call is in flight when the second is read: decide identical, decide different, park on `t1`, close on `t3`, resume on `t3`. Replies are delivered through `await_dispatch_status`.

`FakeDispatch.calls` is the list of calls the runner port received. The fake does not move a decision to `answered`, so these runs show the app's behaviour in the gap, not the runner's refusal (read from `dispatch/src/scheduler.rs`, see the facts file).

Run on the tree at the commit `4aba0e5d` (branch `dispatch/609-...`), 2026-12-18 22:11 UTC. Output (the body text cut at 120 characters; the full line is in the run):

```
SPIKE 1 inline identical x2: 200 200 calls=[Decide d1 frontend, Decide d1 frontend]
  second body: "pending"
SPIKE 2 inline different: 200 200  calls=[Decide d1 frontend, Decide d1 backend]
SPIKE 3 in flight identical: [(200, ...), (200, ...)] calls=[Decide d1 frontend, Decide d1 frontend]
SPIKE 4 in flight different: [(200, ...), (200, ...)] calls=[Decide d1 frontend, Decide d1 backend]
SPIKE 5 in flight t1 park x2: [(200, ...), (200, ...)] calls=[Park t1, Park t1]
SPIKE 5 in flight t3 close x2: [(200, ...), (200, ...)] calls=[Close t3, Close t3]
SPIKE 5 in flight t3 resume x2: [(200, ...), (200, ...)] calls=[Resume t3, Resume t3]
```

(`close` on `t1`, an active ticket with open work, is refused `not_closable` 409 at the app with no call, as the code says; `t3` is parked and closable.)

Recommendation: the in-flight window is real on the app side for all four verbs: the second request is not answered from the record because the status still reads `pending` (or `parked`, `active`), so it becomes a second call. The plan's dedupe has to sit in `remote_ticket_command` before `dispatch_inner`, keyed on device and call, with the waiting replies kept beside the first.
