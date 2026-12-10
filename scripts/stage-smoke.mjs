// Stage smoke test against a running service: teacher pairs, a presenter joins
// with the code, uploads a PDF, puts it on stage and draws; a student and the
// teacher both receive it, and a late joiner gets the snapshot.
//   TICKET_SECRET=dev PORT=8104 cargo run &   then   BASE=http://localhost:8104 TICKET_SECRET=dev node scripts/stage-smoke.mjs
import { createHmac } from 'node:crypto'

const BASE = process.env.BASE || 'http://localhost:8104'
const SECRET = process.env.TICKET_SECRET || 'dev'
const WS = BASE.replace(/^http/, 'ws') + '/ws'
const b64 = (s) => Buffer.from(s).toString('base64url')
const ticket = (sub, name, session_id, role) => {
  const p = b64(JSON.stringify({ sub, name, session_id, role, exp: Math.floor(Date.now() / 1000) + 3600 }))
  return p + '.' + createHmac('sha256', SECRET).update(p).digest('base64url')
}
const sid = 'stage-smoke-' + Date.now()
let fail = 0
const ok = (c, m) => { console.log((c ? '✓ ' : '✗ ') + m); if (!c) fail++ }

const r = await fetch(`${BASE}/admin/sessions`, { method: 'POST', headers: { 'content-type': 'application/json', 'x-service-secret': SECRET }, body: JSON.stringify({ id: sid, kind: 'teacher_set', boards_pbn: '', table_count: 0, owner_sub: 'teacher-1' }) })
ok(r.ok, `session created (${r.status})`)

function connect(hello) {
  const ws = new WebSocket(WS)
  const got = []
  const waiters = []
  ws.onmessage = (e) => { const m = JSON.parse(e.data); got.push(m); waiters.forEach((w) => w()) }
  const opened = new Promise((res) => { ws.onopen = () => { ws.send(JSON.stringify(hello)); res() } })
  const until = (pred, ms = 3000) => new Promise((res, rej) => {
    const check = () => { const m = got.find(pred); if (m) { res(m); return true } }
    if (check()) return
    const w = () => check()
    waiters.push(w)
    setTimeout(() => rej(new Error('timeout waiting')), ms)
  })
  return { ws, got, opened, until, send: (m) => ws.send(JSON.stringify(m)) }
}

const teacher = connect({ t: 'hello', ticket: ticket('teacher-1', 'Professor Plum', sid, 'teacher') })
await teacher.opened
await teacher.until((m) => m.t === 'lobby')
teacher.send({ t: 'stage_pair' })
const { code } = await teacher.until((m) => m.t === 'stage_code')
ok(/^\d{6}$/.test(code), `pairing code ${code}`)

const student = connect({ t: 'hello', ticket: ticket('guest-ana', 'Ana', sid, 'guest') })
await student.opened
await student.until((m) => m.t === 'welcome')

const bad = await fetch(`${BASE}/stage/blob`, { method: 'POST', headers: { 'x-stage-code': '000000' }, body: '%PDF-1.4 x' })
ok(bad.status === 403, 'upload refused without a current code')
const pdf = Buffer.from('%PDF-1.4\n% stage smoke test\n')
const up = await (await fetch(`${BASE}/stage/blob`, { method: 'POST', headers: { 'x-stage-code': code, origin: 'http://localhost:5173' }, body: pdf })).json()
ok(up.hash && up.hash.length === 64, `uploaded, hash ${up.hash?.slice(0, 12)}…`)
const back = await fetch(`${BASE}/stage/blob/${up.hash}`, { headers: { origin: 'https://bridge-classroom.org' } })
ok(back.ok && back.headers.get('content-type') === 'application/pdf', 'fetched back as application/pdf')
ok(back.headers.get('access-control-allow-origin') === 'https://bridge-classroom.org', 'CORS allows bridge-classroom.org')

const presenter = connect({ t: 'hello', stage_code: code })
await presenter.opened
await presenter.until((m) => m.t === 'stage_welcome')
ok(true, 'presenter joined with the code')
presenter.send({ t: 'stage_doc', doc: { hash: up.hash, kind: 'pdf', name: 'Smoke lesson', pages: 3 }, page: 1 })
const s1 = await student.until((m) => m.t === 'stage' && m.doc)
ok(s1.doc.name === 'Smoke lesson', 'student got the document')
presenter.send({ t: 'stage_page', page: 2 })
presenter.send({ t: 'stage_stroke', page: 2, stroke: { id: 'k1', tool: 'pen', color: '#d32f2f', width: 0.004, points: [[0.1, 0.1], [0.2, 0.25], [0.3, 0.2]] } })
const st = await student.until((m) => m.t === 'stage_ev' && m.kind === 'stroke')
ok(st.stroke.points.length === 3 && st.page === 2, 'student got the stroke')
await teacher.until((m) => m.t === 'stage_ev' && m.kind === 'stroke')
ok(true, 'teacher got the stroke too')

const late = connect({ t: 'hello', ticket: ticket('guest-ben', 'Ben', sid, 'guest') })
await late.opened
const snap = await late.until((m) => m.t === 'stage' && m.doc)
ok(snap.page === 2 && snap.strokes['2']?.length === 1, 'late joiner got page 2 with its ink')

presenter.send({ t: 'stage_stroke', stroke: { id: 'x', width: 0.01, points: [[9, 9]] } })
const err = await presenter.until((m) => m.t === 'error')
ok(err.code === 'stroke.points', 'bad stroke rejected to the presenter only')

presenter.ws.close()
await student.until((m) => m.t === 'stage_ev' && m.kind === 'presenter' && m.connected === false)
ok(true, 'viewers told the presenter left')

await fetch(`${BASE}/admin/sessions/${sid}`, { method: 'DELETE', headers: { 'x-service-secret': SECRET } })
const reuse = connect({ t: 'hello', stage_code: code })
await reuse.opened
const e2 = await reuse.until((m) => m.t === 'error')
ok(e2.code === 'bad_code', 'code stops working when the session ends')
for (const c of [teacher, student, late, reuse]) c.ws.close()
console.log(fail ? `${fail} failed` : 'all stage checks passed')
process.exit(fail ? 1 : 0)
