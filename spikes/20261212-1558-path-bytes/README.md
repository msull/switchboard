Question: Which bytes of a file name reach the host's request path when the web page fetches it, with and without `encodeURIComponent`?
Answer: Unencoded, ASCII letters, digits and !$%&()*+,-.:;=@[]_~ and the apostrophe arrive as written in Chromium and WebKit, while encodeURIComponent changes most of that punctuation and neither way delivers a space or non-ASCII, so a host that does not decode cannot serve such names.

# Path bytes from fetch() to the server

The host takes the request path as sent (`src/adapters/remote.rs:580-596`,
`src/app.rs` `serve_remote` and `remote_file_route`): no percent-decoding,
and the target is cut at the first `?`. So a name is reachable only if its
bytes arrive unchanged and it holds no `?`.

`?` is listed as arriving unchanged below (the probe records the whole
target), but the host cuts there. `|` differs: WebKit sends it as is,
Chromium sends `%7C`. A segment `%2e` or `%2E%2E` is resolved as a dot
segment, naming another path.

## Command

```sh
./run.sh
```

Playwright 1.65.1's WebKit is not iOS Safari; the encode sets come from
the URL Standard, which both follow.

## Output

```
== chromium 159.0.8154.6
name | encodeURIComponent: arrives | same? | unencoded: arrives | same?
docs/plan.md | docs/plan.md | yes | docs/plan.md | yes
my notes.md | my%20notes.md | NO | my%20notes.md | NO
a%20b.md | a%2520b.md | NO | a%20b.md | yes
100%.md | 100%25.md | NO | 100%.md | yes
a+b.md | a%2Bb.md | NO | a+b.md | yes
app/[id]/page.tsx | app/%5Bid%5D/page.tsx | NO | app/[id]/page.tsx | yes
@scope/a&b=c.md | %40scope/a%26b%3Dc.md | NO | @scope/a&b=c.md | yes
a,b;c:d$e.md | a%2Cb%3Bc%3Ad%24e.md | NO | a,b;c:d$e.md | yes
it's(1)!*~.md | it's(1)!*~.md | yes | it's(1)!*~.md | yes
q?.md | q%3F.md | NO | q?.md | yes
h#.md | h%23.md | NO | h | NO
café.md | caf%C3%A9.md | NO | caf%C3%A9.md | NO
a|b.md | a%7Cb.md | NO | a%7Cb.md | NO
a^b.md | a%5Eb.md | NO | a%5Eb.md | NO
a\b.md | a%5Cb.md | NO | a/b.md | NO
{x}.md | %7Bx%7D.md | NO | %7Bx%7D.md | NO
q".md | q%22.md | NO | q%22.md | NO
a<b>.md | a%3Cb%3E.md | NO | a%3Cb%3E.md | NO
a`b.md | a%60b.md | NO | a%60b.md | NO
x/%2e/y.md | x/%252e/y.md | NO | x/y.md | NO
x/%2E%2E/y.md | x/%252E%252E/y.md | NO | y.md | NO
ASCII unchanged, unencoded: !$%&'()*+,-.0123456789:;=?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[]_abcdefghijklmnopqrstuvwxyz~
ASCII unchanged, encodeURIComponent: !'()*-.0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~
== webkit 27.2
name | encodeURIComponent: arrives | same? | unencoded: arrives | same?
docs/plan.md | docs/plan.md | yes | docs/plan.md | yes
my notes.md | my%20notes.md | NO | my%20notes.md | NO
a%20b.md | a%2520b.md | NO | a%20b.md | yes
100%.md | 100%25.md | NO | 100%.md | yes
a+b.md | a%2Bb.md | NO | a+b.md | yes
app/[id]/page.tsx | app/%5Bid%5D/page.tsx | NO | app/[id]/page.tsx | yes
@scope/a&b=c.md | %40scope/a%26b%3Dc.md | NO | @scope/a&b=c.md | yes
a,b;c:d$e.md | a%2Cb%3Bc%3Ad%24e.md | NO | a,b;c:d$e.md | yes
it's(1)!*~.md | it's(1)!*~.md | yes | it's(1)!*~.md | yes
q?.md | q%3F.md | NO | q?.md | yes
h#.md | h%23.md | NO | h | NO
café.md | caf%C3%A9.md | NO | caf%C3%A9.md | NO
a|b.md | a%7Cb.md | NO | a|b.md | yes
a^b.md | a%5Eb.md | NO | a%5Eb.md | NO
a\b.md | a%5Cb.md | NO | a/b.md | NO
{x}.md | %7Bx%7D.md | NO | %7Bx%7D.md | NO
q".md | q%22.md | NO | q%22.md | NO
a<b>.md | a%3Cb%3E.md | NO | a%3Cb%3E.md | NO
a`b.md | a%60b.md | NO | a%60b.md | NO
x/%2e/y.md | x/%252e/y.md | NO | x/y.md | NO
x/%2E%2E/y.md | x/%252E%252E/y.md | NO | y.md | NO
ASCII unchanged, unencoded: !$%&'()*+,-.0123456789:;=?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[]_abcdefghijklmnopqrstuvwxyz|~
ASCII unchanged, encodeURIComponent: !'()*-.0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz~
```

## Recommendation

With the route unchanged, do not use `encodeURIComponent` on a file
path. Send the segments unencoded only when every segment matches
``[A-Za-z0-9!$%&'()*+,\-.:;=@\[\]_~]+`` and none is a dot segment
(`.`, `..`, `%2e` forms, any case); for any other name say the page
cannot open it.
