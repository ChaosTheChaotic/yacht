# yacht socket protocol

Everything that isnt the daemon (the CLI, the Qt bridge, your own scripts) is a
client of this. Socket: `$XDG_RUNTIME_DIR/yacht/yacht.sock` (override with
`YACHT_SOCK`), mode 0600.

Framing: one JSON object on one line ending in `\n`, optionally followed by raw
bytes. A reply has the same shape; its body is present iff the header has `len`.
A connection can carry any number of requests.

| request | notes |
|---|---|
| `{"op":"put","mime":"text/plain","source":"myapp","len":N}` + N bytes | `mime` optional (sniffed); `source` is a free-form label shown in `yacht list`. Reply: `{"ok":true,"id":42,"dup":false}`. Blank text is ignored (`ok`, no `id`). |
| `{"op":"get","id":42}` | `id` omitted = newest. Reply header has `mime`, `len`, then the bytes. |
| `{"op":"list","limit":50,"offset":0,"pinned":false}` | Reply `items`: id, mime, size, stored, preview, pinned, text, used_at (ms), source. |
| `{"op":"search","pattern":"re","limit":50,"icase":false,"literal":false}` | Rust regex syntax; text entries only; newest first. |
| `{"op":"pin","id":42,"pinned":true}`, `{"op":"del","id":42}`, `{"op":"wipe","keep_pinned":true}`, `{"op":"stats"}` | |
| `{"op":"watch"}` | Turns the connection into a push stream: one line per new or re-copied entry, `{"ok":true,"event":"put","id":42,"dup":false,"mime":"...","source":"..."}`. Use a second connection for `get`. Never poll. |

Errors: `{"ok":false,"error":"..."}`. Max entry size 64 MiB.

## Bridging a program that exposes its clipboard some other way

You rarely need the socket directly: `yacht copy --source NAME < data` (stdin ->
entry) and `yacht paste` (newest entry -> stdout) cover scripts. For example, to
mirror any file a program rewrites on each copy, use `inotifywait -m -e
close_write DIR | while read ...; do yacht copy --source NAME < "$file"; done`.
That is event-driven; keep such per-program glue in your own config, not here.
