Question: Which fields make switchboard-mcp's ticket replies large, and which replies and files pass Claude Code's 50,000-character limit on a real host?
Answer: Settled decisions made the old list large (640,412 characters for 123 tickets against 127,944 without them); today `stages` and `title` lead the list, attempts and decisions lead the detail, and checks logs and images pass the limit while notes, plans and round files do not.

# Reply and file sizes

Run on 2026-12-07 on the development Mac's own Dispatch data (123
tickets, 5 active), which is not the host the issue was met on. Both
scripts only read: `measure.py` sends one `status` query to
`dispatch.sock` and reads `events.jsonl`; `files.py` stats the ticket
tree. Neither prints a title, a path or a project name.

```sh
python3 -I measure.py   # output.txt
python3 -I files.py     # files-output.txt
```

The replies are rebuilt in Python from the status views, following
`TicketSummary`, `TicketDetail` and `TicketEvent` in
`src/core/tickets.rs`, indented by two as `mcp/src/server.rs` prints
them. They are estimates: `standing` is a 40-character stand-in, the
port's envelope, masking and string cuts are not applied, the checks
log entry is left out of an attempt's files, and characters are
counted, not tokens.

## Recommendation

Bound replies by characters (50,000 is where Claude Code saves a result
to a file). A short line per ticket fits for this many tickets with no
state filter; the detail and the file read need their own bound.
