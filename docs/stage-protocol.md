# The stage: mirroring the teacher's lesson to the class

The teacher presents from lesson-stage on an iPad (or the browser presenter
page in Bridge Classroom). Students see the same page and the same Pencil ink
on their class page, drawn by their own browser: no video. The table service
relays it, because students in a class session are already connected here.

Code: `src/stage.rs` (state, validation, pairing, blob store),
`src/routes/stage.rs` (HTTP blobs), `src/routes/ws.rs` (presenter connection,
forwarding to viewers). Smoke test: `scripts/stage-smoke.mjs`.

## Pairing

1. The teacher console sends `{"t":"stage_pair"}` on its session connection
   and gets `{"t":"stage_code","code":"472916","expires_in":43200,"presenter":false}`.
   A new code replaces the session's previous one; codes last 12 hours and stop
   working when the session closes.
2. The presenter opens a WebSocket to `/ws` and sends
   `{"t":"hello","stage_code":"472916"}` as its first frame. The reply is
   `{"t":"stage_welcome","session_id":"…","stage":{…snapshot…}}` so a presenter
   that reconnects can pick up where it was.

The code only lets its holder present to that one session.

## Documents (HTTP)

| | |
|---|---|
| `POST /stage/blob` | body = the PDF or picture (≤ 40 MB), header `x-stage-code: <code>` → `{"hash":"<sha256 hex>","bytes":N}` |
| `GET /stage/blob/:hash` | the file, `Cache-Control: immutable` |

Files are stored by content hash, so re-sending the same PDF costs nothing.
CORS allows the Bridge Classroom origins, `*.github.io` and local Vite.

## Presenter → service

| frame | meaning |
|---|---|
| `{"t":"stage_doc","doc":{"hash","kind":"pdf"\|"image","name","pages"},"page":1}` | put a document on stage (upload it first) |
| `{"t":"stage_page","page":N}` | turn to page N (clamped to the document) |
| `{"t":"stage_view","view":{"w":W,"h":H,"cx":X,"cy":Y}}` | the region of the page the presenter can see: W × H as fractions of the page's width and height (each 1/8–1; a landscape iPad at its fit width is about `w:1, h:0.5`), centred on the page-relative point X, Y, which is kept where the region stays on the page. Or `{"z":Z,"cx":X,"cy":Y}`: a page-shaped region 1/Z across. `"view":null`, or a region covering the whole page, is the whole page. A page turn or a new document resets to the whole page. Send it throttled while pinching (~20 a second). |
| `{"t":"stage_stroke","page":N,"stroke":{"id","tool":"pen"\|"highlighter"\|"marker","color":"#rrggbb","width":W,"points":[[x,y],…]}}` | one finished stroke (a point may be `[x,y,w]`, w = the pen width there); one with an id already on the page replaces it (so a reconnecting presenter can resend its ink) |
| `{"t":"stage_erase","page":N,"ids":["…"]}` | remove strokes |
| `{"t":"stage_clear","page":N}` | remove all ink on a page |
| `{"t":"stage_end"}` | take the stage down (the console can send this too) |

**Coordinates are page-relative:** `x` and `y` run 0–1 across the page's width
and height (PDF page box), and `width` is a fraction of the page width. A
viewer at any size scales them. A point may carry a third number, the pen's width
there (pressure) as a fraction of the page width: `[x, y, w]`; `width` is
then the stroke's average. Points are rounded to four decimals (~0.06 pt
on a letter page; three showed steps in a stroke at 8× zoom). Limits: 5,000 points per stroke, 4,000 strokes per page.
A rejected frame gets `{"t":"error","code":…}` back to the presenter only.

Ink is kept per document and page, so returning to an earlier PDF in the same
class shows its ink again.

## Service → everyone in the session

- On join (if something is on stage, the class video is on, or the class isn't at their tables) and after every `stage_doc` / `stage_end`:
  `{"t":"stage","doc":{…}|null,"page":N,"strokes":{"<page>":[stroke,…]},"presenter":true|false,"focus":…,"feature":{…}|null,"video":{…}|null}`
- Changes: `{"t":"stage_ev","kind":"page"|"stroke"|"erase"|"clear","page":N,…}`; a zoom is `{"t":"stage_ev","kind":"view","view":{…}|null}` (the snapshot carries `"view"` too). Viewers show the presenter's region, shaped like it (a landscape presenter gives a landscape view), so every screen shows what the presenter sees. The service fills in `z` (= 1/w) and `w`/`h` on every view it forwards.
  with `stroke` or `ids` as sent.
- `{"t":"stage_ev","kind":"presenter","connected":bool}` when the presenter joins or leaves.
- `{"t":"stage_ev","kind":"focus","focus":"present"|"screen"|"tables"|"feature","feature":{"table":ID,"show":["N","S"]}|null}`
  when the class is sent to the stage, the teacher's shared screen, back to
  their tables, or to watch one featured table (the snapshot carries `"focus"`
  and `"feature"` too; `feature` is null except while featuring).
- `{"t":"stage_ev","kind":"feature","feature":{"table":ID,"show":[…]}}` when the
  teacher changes which of the featured table's hands are shown.
- `{"t":"stage_ev","kind":"video","video":{"session":"…","token":"…"}|null}` when
  the teacher's class video goes on or off (the snapshot carries `"video"` too).

## Console → service: where the class looks

`{"t":"stage_focus","focus":"present"|"screen"|"tables"|"feature"}`, from the teacher
console's Present | Screen | Tables switch, sends every student's page to the
stage, the teacher's shared window, back to their table, or to a featured
table (below). Students can still
peek at the others. A different document on
stage turns it to `present`; the same document again (a presenter reconnecting)
leaves it alone; `stage_end` turns `present` to `tables`. The stage itself stays up
across the switch, so switching back carries on where it was.

## Console → service: featuring a table

`{"t":"stage_focus","focus":"feature","table":ID,"show"?:["N","S"]}` features one
table: everyone not playing at it watches its live play instead of their own
table, which simply waits (nothing pauses on the service; bots at a table
where no one is present rest as usual). The players at the featured table carry
on as normal; they see from the focus event that they are featured. `show` is
the hands the watching class sees face up, any subset of N, E, S, W
(deduplicated, sent back in N, E, S, W order); it defaults to N and S. A table
not in the session is `{"t":"error","code":"bad_table"}`, a bad list `bad_show`,
both to the console only.

`{"t":"stage_feature_show","show":[…]}` changes the shown hands while featuring
(`not_featuring` otherwise, `bad_show` on a bad list) and is announced as
`kind:"feature"` above.

Any other focus stops featuring, as does a new document on stage (that turns
the focus to `present`). Removing the featured table (`remove_table`) turns the
focus back to `tables` with the usual focus event; closing the session drops
the stage altogether.

### The featured stream

Every session connection that isn't a host and isn't seated at the featured
table (players at other tables, and people waiting or watching in the lobby)
is sent the featured table's own stream, each frame wrapped:

- `{"t":"featured","table":ID,"frame":{"t":"snapshot",…}}`: the table's full
  snapshot (the same one a kibitzing teacher gets, all four hands; the client
  shows only the hands in `show`), when featuring starts, right after the
  welcome / snapshot / stage frames of a connection that joins while
  featuring, and again whenever that connection falls behind.
- `{"t":"featured","table":ID,"frame":{"t":"event",…}}`: each of that table's
  events as its players get them (bids, cards, claims, seat and roster
  updates, `board_advanced`, `board_complete`, `table_removed`, …). None of
  these is private to a seat: the display relay and peeks travel on other
  channels and are not forwarded.
- `{"t":"featured","table":null}`: stop watching (featuring ended, moved to
  another table, which then follows with its own snapshot, or this person was
  seated at the featured table). Someone moved off the featured table starts
  getting it.

The console doesn't get it (it kibitzes the table with `{"t":"kibitz"}`) unless
its hello carried `"watch_featured":true`, which the class recorder sends so it
records what a student sees.

## Console → service: the class video

`{"t":"stage_video","video":{"session":"…","token":"…"}}` when the teacher turns
the class video on: the Zoom Video SDK session name and a participant token
(role 0) that the teacher's browser got from the zoom-tokens Worker. Every
connection gets it, so students join the video without a Zoom account or any
sign-in; the video itself runs between each browser and Zoom.
`{"t":"stage_video","video":null}` turns it off, and sends a class watching the
screen back to their tables.

A viewer that falls behind gets a fresh `stage` snapshot instead of the missed
changes.

## Not yet

Ink while it is being drawn (strokes arrive when the Pencil lifts), a pointer
dot, and zoomed views. Pictures of web pages arrive as `kind:"image"`
documents with one page.
